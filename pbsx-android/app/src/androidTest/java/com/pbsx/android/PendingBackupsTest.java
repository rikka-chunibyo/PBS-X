package com.pbsx.android;

import static org.junit.Assert.*;

import android.content.Context;
import android.content.ContextWrapper;
import android.content.SharedPreferences;
import android.os.ParcelFileDescriptor;
import androidx.test.ext.junit.runners.AndroidJUnit4;
import androidx.test.platform.app.InstrumentationRegistry;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.UUID;
import org.json.JSONArray;
import org.json.JSONObject;
import org.junit.Test;
import org.junit.runner.RunWith;

@RunWith(AndroidJUnit4.class)
public class PendingBackupsTest {
  private Context isolated() {
    Context base = InstrumentationRegistry.getInstrumentation().getTargetContext();
    String prefix = "resume-fixture-" + UUID.randomUUID();
    File root = new File(base.getFilesDir(), prefix);
    assertTrue(root.mkdirs());
    return new ContextWrapper(base) {
      @Override
      public File getFilesDir() {
        return root;
      }

      @Override
      public SharedPreferences getSharedPreferences(String name, int mode) {
        return base.getSharedPreferences(prefix + name, mode);
      }
    };
  }

  JSONObject run(Context c) throws Exception {
    BackupJob job = new BackupJob();
    job.sources.put(
        new JSONObject().put("label", "Download").put("uri", "content://fixture/tree/download"));
    JobStore.save(c, job);
    String history = JobStore.start(c, job, "backup"), hex = repeat("ab", 32);
    String source = PendingBackups.sourceIdentity(hex, job);
    JSONObject descriptor =
        new JSONObject()
            .put("version", 1)
            .put("token", hex)
            .put("state_key", repeat("cd", 32))
            .put("binding", hex)
            .put("source", source)
            .put("store", job.store)
            .put("namespace", job.namespace)
            .put("backup_id", job.backupID)
            .put("job_id", job.id)
            .put("job_name", job.name)
            .put("stamp", 12345)
            .put("prepared", 2)
            .put("confirmed", 2)
            .put("files", 1)
            .put("bytes", 65536)
            .put("uploaded", 20000);
    return new JSONObject()
        .put("job", job.json())
        .put("history", history)
        .put("device", hex)
        .put("source", source)
        .put("descriptor", descriptor.toString())
        .put("state", "paused")
        .put("automatic", false);
  }

  @Test
  public void temporaryConnectionFailureKeepsTheSameResumableRun() throws Exception {
    Context c = isolated();
    try {
      JSONObject task = run(c);
      String jobId = task.getJSONObject("job").getString("id");
      long occurrence = System.currentTimeMillis();
      task.put("state", "running").put("occurrence", occurrence);
      PendingBackups.put(c, task);
      Operations.TemporaryConnectionException connection =
          Operations.temporaryConnectionFailure(
              new Exception(
                  "PBSX_TEMPORARY_CONNECTION: PBS is temporarily unavailable (HTTP 503)"));
      assertNotNull(connection);
      assertNull(Operations.temporaryConnectionFailure(new Exception("Permission refused")));
      for (boolean scheduled : new boolean[] {true, false}) {
        Operations.Cancellation cancel = new Operations.Cancellation();
        cancel.scheduled = scheduled;
        Operations.keepBackupForRetry(c, task, cancel, connection);
        assertTrue(cancel.paused());
        PendingBackups.forgetCache();
        JSONObject saved = PendingBackups.get(c, jobId);
        assertTrue(PendingBackups.canResume(saved));
        assertEquals("paused", saved.getString("state"));
        assertEquals(task.getString("descriptor"), saved.getString("descriptor"));
        assertEquals(task.getString("history"), saved.getString("history"));
        assertEquals(occurrence, saved.getLong("occurrence"));
        assertEquals(scheduled, saved.getBoolean("automatic"));
        assertEquals("paused", JobStore.history(c).getJSONObject(0).getString("state"));
      }
      task.put("state", "cancelling");
      PendingBackups.put(c, task);
      try {
        Operations.keepBackupForRetry(c, task, new Operations.Cancellation(), connection);
        fail("An interrupted discard became a resumable backup");
      } catch (Operations.TemporaryConnectionException expected) {
        assertEquals("cancelling", PendingBackups.get(c, jobId).getString("state"));
      }
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void scheduleRefreshDoesNotReplaceTheJobWhenItsTaskGetsACheckpoint() throws Exception {
    Context c = isolated();
    JSONObject task = run(c);
    BackupJob job = BackupJob.from(task.getJSONObject("job"));
    job.hours = 12;
    JobStore.save(c, job);
    android.app.job.JobScheduler scheduler = c.getSystemService(android.app.job.JobScheduler.class);
    try {
      ScheduleService.configureAll(c);
      android.app.job.JobInfo initial = scheduler.getPendingJob(job.schedulerId);
      String hash = initial.getExtras().getString("config_hash");
      long due = initial.getExtras().getLong("due");
      PendingBackups.put(c, task.put("automatic", true));
      ScheduleService.configureAll(c);
      android.app.job.JobInfo checkpoint = scheduler.getPendingJob(job.schedulerId);
      assertEquals(
          "Creating a task would replace/stop the running scheduled job",
          hash,
          checkpoint.getExtras().getString("config_hash"));
      assertEquals(due, checkpoint.getExtras().getLong("due"));
      assertEquals(initial.getMinLatencyMillis(), checkpoint.getMinLatencyMillis());
      job.name = "New label for the next task";
      job.wifi = false;
      job.charging = false;
      JobStore.save(c, job);
      ScheduleService.configureAll(c);
      android.app.job.JobInfo frozen = scheduler.getPendingJob(job.schedulerId);
      assertEquals(hash, frozen.getExtras().getString("config_hash"));
      assertTrue(frozen.isRequireCharging());
      PendingBackups.remove(c, job.id);
      ScheduleService.configureAll(c);
      android.app.job.JobInfo changed = scheduler.getPendingJob(job.schedulerId);
      assertNotEquals(hash, changed.getExtras().getString("config_hash"));
      assertFalse(changed.isRequireCharging());
    } finally {
      scheduler.cancel(job.schedulerId);
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void failedTasksAreTerminalWithoutResumingAndDoNotHoldSchedules() throws Exception {
    Context c = isolated();
    JSONObject run = run(c);
    BackupJob job = BackupJob.from(run.getJSONObject("job"));
    job.hours = 12;
    JobStore.save(c, job);
    run.put("state", "failed").put("message", "Synthetic source failed");
    PendingBackups.put(c, run);
    JobStore.state(c, run.getString("history"), "failed", "Synthetic source failed");
    assertTrue(PendingBackups.cleanupOnly(PendingBackups.get(c, job.id)));
    assertFalse(PendingBackups.canResume(PendingBackups.get(c, job.id)));
    assertTrue(JobStore.history(c).getJSONObject(0).has("finished"));
    android.app.job.JobScheduler scheduler = c.getSystemService(android.app.job.JobScheduler.class);
    try {
      ScheduleService.configureAll(c);
      assertNotNull(scheduler.getPendingJob(job.schedulerId));
      // A failed task retains only its cleanup key until the next attempt.
      assertEquals(
          run.getString("descriptor"), PendingBackups.get(c, job.id).getString("descriptor"));
    } finally {
      scheduler.cancel(job.schedulerId);
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void aJobCannotReplaceItsTaskButOtherJobsCanRunWhileItIsPaused() throws Exception {
    Context c = isolated();
    JSONObject run = run(c);
    PendingBackups.put(c, run);
    BackupJob job = BackupJob.from(run.getJSONObject("job"));
    try {
      JobStore.start(c, job, "backup");
      fail("Started a second task for one job");
    } catch (Exception expected) {
      assertTrue(expected.getMessage().contains("unfinished"));
    }
    try {
      PendingBackups.put(
          c, new JSONObject(run.toString()).put("history", UUID.randomUUID().toString()));
      fail("Replaced another task's recovery descriptor");
    } catch (Exception expected) {
      assertTrue(expected.getMessage().contains("unfinished"));
    }
    BackupJob other = new BackupJob();
    String history = JobStore.start(c, other, "backup");
    JobStore.finish(c, history, true, "Synthetic other job completed");
    assertEquals(run.getString("history"), PendingBackups.get(c, job.id).getString("history"));
    ExportCache.remove(c.getFilesDir());
    PendingBackups.forgetCache();
  }

  private String repeat(String value, int count) {
    return new String(new char[count]).replace("\0", value);
  }

  @Test
  public void failedJournalCommitCannotBecomeACachedRecoveryRecord() throws Exception {
    Context c = isolated();
    JSONObject task = run(c);
    File target = new File(c.getFilesDir(), "pending-backups-v1");
    assertTrue(target.mkdir());
    File sentinel = new File(target, "keep");
    Files.write(sentinel.toPath(), new byte[] {7});
    try {
      try {
        PendingBackups.install(c, new JSONArray().put(task));
        fail("A failed journal commit was acknowledged");
      } catch (Exception expected) {
      }
      assertArrayEquals(new byte[] {7}, Files.readAllBytes(sentinel.toPath()));
      // Do not clear the cache here: the failed commit must invalidate it itself.
      try {
        PendingBackups.all(c);
        fail("Damaged storage was hidden by an uncommitted cached task");
      } catch (Exception expected) {
      }
      assertArrayEquals(new String[] {"pending-backups-v1"}, c.getFilesDir().list());
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void anUncommittedLegacyFirstWriteIsNotTreatedAsNoTasks() throws Exception {
    Context c = isolated();
    Files.write(new File(c.getFilesDir(), "pending-backups-v1.new").toPath(), new byte[] {1, 2, 3});
    PendingBackups.forgetCache();
    try {
      try {
        PendingBackups.all(c);
        fail("Uncommitted recovery data was treated as empty storage");
      } catch (java.io.FileNotFoundException expected) {
      }
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  private Context refusingPreferenceWrites(Context base) {
    return refusingPreferenceWrites(base, null);
  }

  private Context refusingPreferenceWrites(Context base, String key) {
    return new ContextWrapper(base) {
      @Override
      public SharedPreferences getSharedPreferences(String name, int mode) {
        SharedPreferences prefs = base.getSharedPreferences(name, mode);
        return (SharedPreferences)
            java.lang.reflect.Proxy.newProxyInstance(
                SharedPreferences.class.getClassLoader(),
                new Class<?>[] {SharedPreferences.class},
                (proxy, method, args) -> {
                  if (!method.getName().equals("edit")) return method.invoke(prefs, args);
                  SharedPreferences.Editor editor = prefs.edit();
                  boolean[] refused = {key == null};
                  return java.lang.reflect.Proxy.newProxyInstance(
                      SharedPreferences.Editor.class.getClassLoader(),
                      new Class<?>[] {SharedPreferences.Editor.class},
                      (editProxy, editMethod, editArgs) -> {
                        if (editMethod.getName().equals("putString")
                            && key != null
                            && key.equals(editArgs[0])) refused[0] = true;
                        if (editMethod.getName().equals("commit") && refused[0]) {
                          // Model SharedPreferences exposing the new value in
                          // memory even though commit reported disk failure.
                          if (key != null) editor.apply();
                          return false;
                        }
                        Object result = editMethod.invoke(editor, editArgs);
                        return result == editor ? editProxy : result;
                      });
                });
      }
    };
  }

  @Test
  public void completedBackupKeepsSuccessAndItsCheckpointUntilScheduleAdvances() throws Exception {
    Context c = isolated();
    try {
      JSONObject task = run(c);
      BackupJob job = BackupJob.from(task.getJSONObject("job"));
      job.hours = 12;
      JobStore.save(c, job);
      long due = System.currentTimeMillis() - 3600000;
      String schedule =
          new JSONObject()
              .put(job.id, new JSONObject().put("signature", "interval/12").put("due", due))
              .toString();
      assertTrue(
          c.getSharedPreferences("jobs-v1", 0)
              .edit()
              .putString("schedule_state", schedule)
              .commit());
      String history = task.getString("history");
      task.put("occurrence", due).put("automatic", true);
      PendingBackups.put(c, task);
      JSONObject snapshot = new JSONObject().put("snapshot", "host/main/2026-11-24T12:00:00Z");

      String result =
          Operations.finishBackup(
              refusingPreferenceWrites(c, "schedule_state"), job, history, task, snapshot);
      assertTrue(result, result.startsWith("Backup complete"));
      assertTrue(result, result.contains("Could not save the next schedule time"));
      assertEquals(
          task.getString("descriptor"), PendingBackups.get(c, job.id).getString("descriptor"));
      assertTrue(
          "Failed commit changed the visible occurrence", ScheduleState.isDue(c, job.id, due));
      JSONObject success = JobStore.history(c).getJSONObject(0);
      assertEquals("success", success.getString("state"));

      JobStore.state(c, history, "running", "Rechecking the previous snapshot");
      JobStore.state(c, history, "failed", "Temporary connectivity failure while checking");
      JobStore.finish(c, history, false, "Temporary error");
      assertEquals(success.toString(), JobStore.history(c).getJSONObject(0).toString());

      assertFalse(Operations.finishBackup(c, job, history, task, snapshot).contains("cleanup"));
      assertNull(PendingBackups.get(c, job.id));
      long next = ScheduleState.due(c, job, false);
      assertTrue(next > System.currentTimeMillis());
      // After successful cleanup, a stale callback cannot advance the new due time.
      ScheduleService.advanceCompletedOccurrence(c, job.id, due);
      assertTrue(ScheduleState.isDue(c, job.id, next));
      assertEquals(success.toString(), JobStore.history(c).getJSONObject(0).toString());
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void completionAndRecoveryRefuseUnsavedActivityAndKeepCheckpoint() throws Exception {
    Context c = isolated();
    JSONObject task = run(c);
    String jobID = task.getJSONObject("job").getString("id");
    PendingBackups.put(c, task);
    Context failing = refusingPreferenceWrites(c);
    try {
      try {
        JobStore.finish(
            refusingPreferenceWrites(c, "history"),
            task.getString("history"),
            true,
            "Synthetic completed backup");
        fail("Completion silently accepted an unsuccessful durable write");
      } catch (Exception expected) {
        assertTrue(expected.getMessage().contains("save backup activity"));
      }
      assertEquals("running", JobStore.history(c).getJSONObject(0).getString("state"));
      try {
        JobStore.recover(failing);
        fail("Recovery silently accepted an unsuccessful durable write");
      } catch (Exception expected) {
        assertTrue(expected.getMessage().contains("save recovered activity"));
      }
      assertEquals(
          task.getString("descriptor"), PendingBackups.get(c, jobID).getString("descriptor"));
      // Missing activity is also a failure, so finishBackup cannot erase the
      // only recovery descriptor after an interrupted or damaged settings write.
      try {
        JobStore.finish(c, UUID.randomUUID().toString(), true, "Unknown activity");
        fail("Completion accepted an absent activity entry");
      } catch (Exception expected) {
        assertTrue(expected.getMessage().contains("activity entry is missing"));
      }
      JobStore.finish(c, task.getString("history"), true, "Durably completed");
      assertEquals("success", JobStore.history(c).getJSONObject(0).getString("state"));
      assertTrue(JobStore.history(c).getJSONObject(0).has("finished"));
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void terminalCheckpointRepairsPausedActivityAfterInterruptedStateWrite() throws Exception {
    Context c = isolated();
    JSONObject task = run(c);
    String history = task.getString("history");
    try {
      PendingBackups.put(c, task);
      JobStore.state(c, history, "paused", "Paused by you");
      JobStore.recover(c);
      assertEquals("Paused by you", JobStore.history(c).getJSONObject(0).getString("message"));
      assertFalse(JobStore.history(c).getJSONObject(0).has("finished"));
      for (String terminal : new String[] {"failed", "cancelling"}) {
        JobStore.state(c, history, "paused", "Previous paused state");
        task.put("state", terminal).put("message", "Terminal checkpoint saved before Activity");
        PendingBackups.put(c, task);
        PendingBackups.forgetCache();
        JobStore.recover(c);
        JSONObject activity = JobStore.history(c).getJSONObject(0);
        assertEquals(
            terminal.equals("failed") ? "failed" : "cancelled", activity.getString("state"));
        assertEquals("Terminal checkpoint saved before Activity", activity.getString("message"));
        assertTrue(activity.has("finished"));
        assertFalse(
            PendingBackups.canResume(
                PendingBackups.get(c, task.getJSONObject("job").getString("id"))));
      }
      // Completion is recorded before checkpoint removal; preserve that success
      // if Android stops in between those two writes.
      JobStore.finish(c, history, true, "Verified completed snapshot");
      task.put("state", "running");
      PendingBackups.put(c, task);
      JobStore.recover(c);
      assertEquals("success", JobStore.history(c).getJSONObject(0).getString("state"));
      assertEquals(
          "Verified completed snapshot", JobStore.history(c).getJSONObject(0).getString("message"));
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void importedActivityCannotAliasAnotherTaskOrRestore() throws Exception {
    Context c = isolated();
    KeyProfiles.addConnection(
        c,
        "Fixture",
        new JSONObject()
            .put("server", "https://fixture.invalid:8007")
            .put("host_id", "test-phone")
            .put("fingerprint", repeat("ab", 32))
            .put("auth_id", "fixture@pbs!resume")
            .put("secret", "synthetic-secret")
            .toString());
    JSONObject task = run(c);
    PendingBackups.put(c, task);
    String original = SettingsTransfer.exportJSON(c);
    try {
      for (int i = 0; i < 3; i++) {
        JSONObject changed = new JSONObject(original);
        JSONObject field =
            changed.getJSONObject("preferences").getJSONObject("jobs-v1").getJSONObject("history");
        JSONArray history = new JSONArray(field.getString("value"));
        if (i == 0) history.put(new JSONObject(history.getJSONObject(0).toString()));
        else if (i == 1) history.getJSONObject(0).put("job_id", "another-job");
        else history.getJSONObject(0).put("kind", "restore");
        field.put("value", history.toString());
        try {
          SettingsTransfer.validate(changed.toString());
          fail("Accepted mismatched or duplicate task history: " + i);
        } catch (Exception expected) {
          assertTrue(expected.getMessage(), expected.getMessage().contains("activity"));
        }
      }
      assertEquals(original, SettingsTransfer.validate(original).toString(2));
      assertEquals(
          task.getString("history"),
          PendingBackups.get(c, task.getJSONObject("job").getString("id")).getString("history"));
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void encryptedRecordSurvivesReloadAndDetectsDamage() throws Exception {
    Context c = isolated();
    JSONObject run = run(c);
    String job = run.getJSONObject("job").getString("id");
    PendingBackups.put(c, run);
    File file = new File(c.getFilesDir(), "pending-backups-v1");
    byte[] sealed = Files.readAllBytes(file.toPath());
    assertFalse(new String(sealed, StandardCharsets.ISO_8859_1).contains("state_key"));
    assertFalse(new String(sealed, StandardCharsets.ISO_8859_1).contains(repeat("cd", 32)));
    PendingBackups.forgetCache();
    assertEquals(run.toString(), PendingBackups.get(c, job).toString());
    Files.move(file.toPath(), new File(file + ".bak").toPath());
    Files.write(file.toPath(), new byte[] {0});
    PendingBackups.forgetCache();
    assertEquals(run.toString(), PendingBackups.get(c, job).toString());
    assertFalse(new File(file + ".bak").exists());
    sealed[sealed.length - 1] ^= 1;
    Files.write(file.toPath(), sealed);
    PendingBackups.forgetCache();
    try {
      PendingBackups.all(c);
      fail("Corruption was treated as no pending backup");
    } catch (Exception expected) {
    }
    ExportCache.remove(c.getFilesDir());
    PendingBackups.forgetCache();
  }

  @Test
  public void historyAndJobDeletionPreservePendingRun() throws Exception {
    Context c = isolated();
    JSONObject run = run(c);
    PendingBackups.put(c, run);
    String jobID = run.getJSONObject("job").getString("id");
    JobStore.recover(c);
    assertEquals("paused", JobStore.history(c).getJSONObject(0).getString("state"));
    for (int i = 0; i < 105; i++) {
      BackupJob other = new BackupJob();
      String id = JobStore.start(c, other, "restore");
      JobStore.finish(c, id, true, "Fixture complete");
    }
    JSONArray history = JobStore.history(c);
    assertEquals(100, history.length());
    boolean found = false;
    for (int i = 0; i < history.length(); i++)
      if (run.getString("history").equals(history.getJSONObject(i).getString("id"))) found = true;
    assertTrue(found);
    try {
      JobStore.delete(c, jobID);
      fail("Deleted a job with a pending backup");
    } catch (Exception expected) {
      assertTrue(expected.getMessage().contains("pending"));
    }
    PendingBackups.remove(c, jobID);
    JobStore.delete(c, jobID);
    assertTrue(JobStore.all(c).isEmpty());
    ExportCache.remove(c.getFilesDir());
    PendingBackups.forgetCache();
  }

  @Test
  public void manualPauseRemovesScheduleAndAutomaticPauseKeepsOriginalDue() throws Exception {
    Context c = isolated();
    JSONObject run = run(c);
    BackupJob job = BackupJob.from(run.getJSONObject("job"));
    job.hours = 12;
    JobStore.save(c, job);
    android.app.job.JobScheduler scheduler = c.getSystemService(android.app.job.JobScheduler.class);
    try {
      ScheduleService.configureAll(c);
      long due = ScheduleState.due(c, job, false);
      assertNotNull(scheduler.getPendingJob(job.schedulerId));
      PendingBackups.put(c, run);
      ScheduleService.configureAll(c);
      assertNull(scheduler.getPendingJob(job.schedulerId));
      assertEquals(due, ScheduleState.due(c, job, false));
      run.put("automatic", true);
      PendingBackups.put(c, run);
      ScheduleService.configureAll(c);
      assertNotNull(scheduler.getPendingJob(job.schedulerId));
      assertEquals(due, scheduler.getPendingJob(job.schedulerId).getExtras().getLong("due"));
    } finally {
      scheduler.cancel(job.schedulerId);
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void settingsRoundTripIncludesRecoverySecretsAndHoldsImportedRuns() throws Exception {
    Context from = isolated(), to = isolated();
    String connection =
        KeyProfiles.addConnection(
            from,
            "Fixture",
            new JSONObject()
                .put("server", "https://fixture.invalid:8007")
                .put("host_id", "test-phone")
                .put("fingerprint", repeat("ab", 32))
                .put("auth_id", "fixture@pbs!resume")
                .put("secret", "synthetic-secret")
                .toString());
    JSONObject run = run(from);
    BackupJob job = BackupJob.from(run.getJSONObject("job"));
    job.connectionID = connection;
    job.excludes = BackupExclusions.parse("Download/cache\n**/*.tmp");
    JobStore.save(from, job);
    String source = PendingBackups.sourceIdentity(run.getString("device"), job);
    JSONObject descriptor = new JSONObject(run.getString("descriptor")).put("source", source);
    run.put("job", job.json())
        .put("automatic", true)
        .put("source", source)
        .put("descriptor", descriptor.toString());
    PendingBackups.put(from, run);
    String exported = SettingsTransfer.exportJSON(from);
    assertEquals(
        run.getString("descriptor"),
        new JSONObject(exported)
            .getJSONArray("pending_backups")
            .getJSONObject(0)
            .getString("descriptor"));
    SettingsTransfer.importJSON(to, exported);
    JSONObject imported = PendingBackups.get(to, job.id);
    assertNotNull(imported);
    assertEquals(run.getString("descriptor"), imported.getString("descriptor"));
    assertFalse(imported.getBoolean("automatic"));
    assertEquals("paused", imported.getString("state"));
    assertEquals(
        job.excludes.toString(), BackupJob.from(imported.getJSONObject("job")).excludes.toString());
    assertTrue(Settings.prefs(to).getBoolean("imported_schedule_hold", false));
    for (String terminalState : new String[] {"failed", "cancelling"}) {
      Context terminal = isolated();
      JSONObject copy = new JSONObject(exported);
      copy.getJSONArray("pending_backups").getJSONObject(0).put("state", terminalState);
      SettingsTransfer.importJSON(terminal, copy.toString());
      JSONObject retained = PendingBackups.get(terminal, job.id);
      assertEquals(terminalState, retained.getString("state"));
      assertTrue(PendingBackups.cleanupOnly(retained));
      assertFalse(PendingBackups.canResume(retained));
      assertEquals(
          terminalState.equals("failed") ? "failed" : "cancelled",
          JobStore.history(terminal).getJSONObject(0).getString("state"));
      assertTrue(JobStore.history(terminal).getJSONObject(0).has("finished"));
      PendingBackups.remove(terminal, job.id);
      ExportCache.remove(terminal.getFilesDir());
    }
    try {
      SettingsTransfer.importJSON(to, exported);
      fail("Replaced an existing pending backup");
    } catch (Exception expected) {
      assertTrue(expected.getMessage().contains("pending"));
    }
    JSONObject config = KeyProfiles.connection(to, connection).getJSONObject("config");
    try {
      KeyProfiles.updateConnection(to, connection, config);
      fail("Updated a pending run's credentials");
    } catch (Exception expected) {
      assertTrue(expected.getMessage().contains("pending"));
    }
    PendingBackups.remove(from, job.id);
    PendingBackups.remove(to, job.id);
    ExportCache.remove(from.getFilesDir());
    ExportCache.remove(to.getFilesDir());
    PendingBackups.forgetCache();
  }

  @Test
  public void scheduledRetryRecoversImportJournalBeforeChoosingNewRun() throws Exception {
    Context c = isolated();
    JSONObject run = run(c);
    BackupJob job = BackupJob.from(run.getJSONObject("job"));
    JSONObject preferences =
        new JSONObject()
            .put("settings", SettingsTransfer.preferences(Settings.prefs(c)))
            .put("jobs-v1", SettingsTransfer.preferences(c.getSharedPreferences("jobs-v1", 0)));
    JSONObject vault =
        Vault.data(c)
            .put("pending_import", preferences)
            .put("pending_import_runs", new JSONArray().put(run));
    Vault.store(c, vault);
    Operations.Cancellation token = new Operations.Cancellation();
    token.scheduled = true;
    String result = Operations.runJob(c, job, null, null, 0, "[\".\"]", "fail", null, token);
    assertTrue(result.contains("held"));
    assertEquals(
        run.getString("descriptor"), PendingBackups.get(c, job.id).getString("descriptor"));
    assertEquals(1, JobStore.history(c).length());
    assertFalse(Vault.data(c).has("pending_import"));
    assertFalse(Operations.running());
    PendingBackups.remove(c, job.id);
    Settings.prefs(c).edit().putBoolean("imported_schedule_hold", true).commit();
    Operations.Cancellation held = new Operations.Cancellation();
    held.scheduled = true;
    assertTrue(
        Operations.runJob(c, job, null, null, 0, "[\".\"]", "fail", null, held).contains("held"));
    assertEquals(1, JobStore.history(c).length());
    ExportCache.remove(c.getFilesDir());
    PendingBackups.forgetCache();
  }

  private static class Exports extends PrivilegedFiles {
    int opened;

    Exports(Context c) {
      super(c);
    }

    @Override
    public ParcelFileDescriptor openExport(String category) {
      opened++;
      try {
        ParcelFileDescriptor[] pipe = ParcelFileDescriptor.createReliablePipe();
        new Thread(
                () -> {
                  try (java.io.OutputStream output =
                          new ParcelFileDescriptor.AutoCloseOutputStream(pipe[1]);
                      java.util.zip.ZipOutputStream zip =
                          new java.util.zip.ZipOutputStream(output)) {
                    zip.putNextEntry(new java.util.zip.ZipEntry("manifest.json"));
                    zip.write("{}".getBytes(StandardCharsets.UTF_8));
                    zip.closeEntry();
                  } catch (Exception e) {
                    throw new RuntimeException(e);
                  }
                })
            .start();
        return pipe[0];
      } catch (Exception e) {
        throw new RuntimeException(e);
      }
    }
  }

  @Test
  public void failedExportMarkerCommitCannotPublishAnUnpreparedSource() throws Exception {
    Context c = isolated();
    String id = UUID.randomUUID().toString();
    try (ExportCache cache = new ExportCache(c, id, false)) {
      File marker = new File(c.getFilesDir(), "pending-exports/" + id + "/sms.zip.complete");
      assertTrue(marker.mkdir());
      File sentinel = new File(marker, "keep");
      Files.write(sentinel.toPath(), new byte[] {9});
      try {
        cache.prepare(
            new Exports(c), new JSONArray().put("sms"), new Operations.Cancellation(), phase -> {});
        fail("Failed marker commit was accepted as a prepared export");
      } catch (Exception expected) {
      }
      assertTrue(cache.files.isEmpty());
      assertArrayEquals(new byte[] {9}, Files.readAllBytes(sentinel.toPath()));
    } finally {
      ExportCache.remove(c.getFilesDir());
      PendingBackups.forgetCache();
    }
  }

  @Test
  public void persistentExportsReuseExactBytesAndRejectMissingOrChangedCache() throws Exception {
    Context c = isolated();
    Exports service = new Exports(c);
    String id = UUID.randomUUID().toString();
    JSONArray categories = new JSONArray().put("contacts");
    File exported;
    byte[] original;
    try (ExportCache cache = new ExportCache(c, id, false)) {
      cache.prepare(service, categories, new Operations.Cancellation(), text -> {});
      exported = cache.files.get("contacts.zip");
      original = Files.readAllBytes(exported.toPath());
    }
    assertTrue(exported.exists());
    assertEquals(1, service.opened);
    try (ExportCache cache = new ExportCache(c, id, true)) {
      cache.prepare(service, categories, new Operations.Cancellation(), text -> {});
      assertArrayEquals(original, Files.readAllBytes(cache.files.get("contacts.zip").toPath()));
    }
    assertEquals(1, service.opened);
    Files.write(exported.toPath(), new byte[] {1, 2, 3});
    try (ExportCache cache = new ExportCache(c, id, true)) {
      try {
        cache.prepare(service, categories, new Operations.Cancellation(), text -> {});
        fail("Regenerated a changed export");
      } catch (Exception expected) {
        assertTrue(expected.getMessage().contains("changed"));
      }
    }
    assertTrue(exported.delete());
    try (ExportCache cache = new ExportCache(c, id, true)) {
      try {
        cache.prepare(service, categories, new Operations.Cancellation(), text -> {});
        fail("Regenerated a missing export");
      } catch (Exception expected) {
        assertTrue(expected.getMessage().contains("missing"));
      }
    }
    assertEquals(1, service.opened);
    ExportCache.discard(c, id);
    ExportCache.remove(c.getFilesDir());
  }
}
