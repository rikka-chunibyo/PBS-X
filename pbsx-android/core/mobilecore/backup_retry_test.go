package mobilecore

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"syscall"
	"testing"

	"github.com/pbs-plus/pxar/backupproxy"
)

type retryJournal func(string) error

func (f retryJournal) SaveJSON(raw string) error { return f(raw) }

func TestResumeSignalsTemporaryUpgradeFailureWithoutRewritingJournal(t *testing.T) {
	server := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/api2/json/admin/datastore/backups/snapshots":
			_, _ = io.WriteString(w, `{"data":[]}`)
		case "/api2/json/backup":
			w.WriteHeader(http.StatusServiceUnavailable)
		default:
			t.Errorf("unexpected request path: %s", r.URL.Path)
			w.WriteHeader(http.StatusBadRequest)
		}
	}))
	defer server.Close()
	client, err := NewClient(configForServer(t, server))
	if err != nil {
		t.Fatal(err)
	}
	_, run := runForTest(t)
	run.Prepared, run.Confirmed = 1, 1
	run.Binding = client.runBinding(run)
	raw, err := json.Marshal(run)
	if err != nil {
		t.Fatal(err)
	}
	journal := retryJournal(func(_ string) error {
		t.Error("Unavailable PBS caused the acknowledged journal to be overwritten")
		return errors.New("unexpected journal write")
	})
	result, err := client.BackupGroupResumable(string(raw), run.Source, &fsDocuments{root: t.TempDir()}, journal, nil)
	if result != "" || err == nil || !strings.HasPrefix(err.Error(), temporaryBackupPrefix) {
		t.Fatalf("expected a retryable failure, got result=%q, error=%v", result, err)
	}
}

func TestNewRunSignalsTemporaryPBSResponseToAndroid(t *testing.T) {
	for _, status := range []int{http.StatusServiceUnavailable, http.StatusForbidden} {
		t.Run(http.StatusText(status), func(t *testing.T) {
			server := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				w.WriteHeader(status)
			}))
			defer server.Close()
			client, err := NewClient(configForServer(t, server))
			if err != nil {
				t.Fatal(err)
			}
			run, err := client.NewBackupRun("backups", "phone", "main", "job-1", "Main", strings.Repeat("56", 32))
			if run != "" || err == nil {
				t.Fatal("an unsuccessful PBS response created a descriptor")
			}
			if strings.HasPrefix(err.Error(), temporaryBackupPrefix) != (status == http.StatusServiceUnavailable) {
				t.Fatalf("wrong retry classification for HTTP %d: %v", status, err)
			}
		})
	}
}

func TestRetryClassificationSeparatesNetworkAndSourceFailures(t *testing.T) {
	for _, err := range []error{
		context.DeadlineExceeded,
		fmt.Errorf("open session: %w", &net.OpError{Op: "dial", Net: "tcp", Err: syscall.ECONNREFUSED}),
		fmt.Errorf("resume response: %w", backupproxy.ErrProtocolDisconnected),
		&backupproxy.ProtocolUpgradeError{Status: http.StatusTooManyRequests, Message: "rate limited"},
	} {
		if !isTemporaryBackupError(err) {
			t.Errorf("temporary failure marked terminal: %v", err)
		}
	}
	for _, err := range []error{
		context.Canceled, io.ErrUnexpectedEOF,
		&net.DNSError{IsNotFound: true},
		errors.New("server certificate fingerprint does not match"),
		&backupproxy.ProtocolUpgradeError{Status: http.StatusForbidden, Message: "permission check failed"},
		errors.New("provider returned a different file"),
	} {
		if isTemporaryBackupError(err) {
			t.Errorf("permanent or user-controlled error marked retryable: %v", err)
		}
	}
}
