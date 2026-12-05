package mobilecore

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"syscall"

	"github.com/pbs-plus/pxar/backupproxy"
)

// Gomobile exposes only the error message to Java. Operations.java consumes
// this prefix, which is added only after classifying the underlying error.
const temporaryBackupPrefix = "PBSX_TEMPORARY_CONNECTION: "

func markTemporaryBackupError(err *error) {
	if isTemporaryBackupError(*err) {
		*err = fmt.Errorf("%s%w", temporaryBackupPrefix, *err)
	}
}

func isTemporaryBackupError(err error) bool {
	if err == nil || errors.Is(err, context.Canceled) {
		return false
	}
	var response interface{ HTTPStatus() int }
	if errors.As(err, &response) {
		return isTemporaryHTTPStatus(response.HTTPStatus())
	}
	var dns *net.DNSError
	if errors.As(err, &dns) {
		return dns.IsTimeout || dns.IsTemporary
	}
	var network net.Error
	return errors.Is(err, backupproxy.ErrProtocolDisconnected) ||
		errors.Is(err, net.ErrClosed) ||
		errors.Is(err, syscall.ECONNREFUSED) || errors.Is(err, syscall.ECONNRESET) ||
		errors.Is(err, syscall.ENETUNREACH) || errors.Is(err, syscall.EHOSTUNREACH) ||
		errors.Is(err, syscall.EPIPE) || (errors.As(err, &network) && network.Timeout())
}

func isTemporaryHTTPStatus(status int) bool {
	switch status {
	case http.StatusRequestTimeout, http.StatusTooManyRequests, http.StatusBadGateway,
		http.StatusServiceUnavailable, http.StatusGatewayTimeout:
		return true
	default:
		return false
	}
}
