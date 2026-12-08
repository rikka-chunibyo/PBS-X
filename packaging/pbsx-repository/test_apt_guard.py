import importlib.util
import io
import fcntl
import os
import pwd
from types import SimpleNamespace
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('guard', Path(__file__).with_name('apt-guard.py'))
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

INSTALLED = 'proxmox-backup-server\tinstalled\n'


class ProtectionTests(unittest.TestCase):
    def test_shared_dispatch_lock_blocks_maintenance_and_is_never_unlinked(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            lock = root/'.pbsx-maintenance.lck'
            with lock.open('w+') as reader, patch.object(guard, 'CONFIG', root), \
                    patch.object(guard.pwd, 'getpwnam', return_value=SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid())):
                inode = lock.stat().st_ino
                fcntl.flock(reader, fcntl.LOCK_SH | fcntl.LOCK_NB)
                with self.assertRaisesRegex(RuntimeError, 'dispatch is busy'):
                    with guard.host_dispatch_gate():
                        self.fail('maintenance overlapped a dispatch mutation')
                fcntl.flock(reader, fcntl.LOCK_UN)
                with guard.host_dispatch_gate():
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(reader, fcntl.LOCK_SH | fcntl.LOCK_NB)
                self.assertEqual(lock.stat().st_ino, inode)
                fcntl.flock(reader, fcntl.LOCK_SH | fcntl.LOCK_NB)

    def test_gate_releases_on_archive_failure(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            with patch.object(guard, 'CONFIG', root), \
                    patch.object(guard.pwd, 'getpwnam', return_value=SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid())):
                with self.assertRaisesRegex(RuntimeError, 'disk full'):
                    with guard.host_dispatch_gate():
                        raise RuntimeError('disk full')
                with guard.host_dispatch_gate():
                    pass

    def test_gate_does_not_follow_symlinks(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = root/'unrelated'
            target.write_text('unchanged')
            (root/'.pbsx-maintenance.lck').symlink_to(target)
            with patch.object(guard, 'CONFIG', root), self.assertRaises(OSError):
                with guard.host_dispatch_gate():
                    self.fail('followed symlink')
            self.assertEqual(target.read_text(), 'unchanged')

    def test_action_protocol_and_removal(self):
        stream = io.StringIO('VERSION 2\nAPT::Something=value\n\n'
                             'unrelated 1 < 2 /tmp/unrelated.deb\n'
                             'proxmox-backup-server 1 < 2 /tmp/server.deb\n'
                             'proxmox-backup-client 1 > - **REMOVE**\n')
        self.assertEqual(guard.actions(stream), {'proxmox-backup-server': '/tmp/server.deb',
                                                'proxmox-backup-client': '**REMOVE**'})

    def test_resolver_cannot_remove_server_without_explicit_opt_in(self):
        packages = ('proxmox-backup-server 4.2.9-1+pbsx3 > - **REMOVE**\n'
                    'proxmox-mail-forward 1.1.0 < 1.2.0 /tmp/forward.deb\n')
        for setting in ('', 'PBSX::AllowServerRemoval=false\n',
                        'Unrelated::AllowServerRemoval=true\n'):
            with self.subTest(setting=setting), self.assertRaisesRegex(RuntimeError, 'would remove the PBS-X server'):
                guard.actions(io.StringIO(f'VERSION 2\n{setting}\n{packages}'))
        allowed = io.StringIO(f'VERSION 2\npbsx::AllowServerRemoval=true\n\n{packages}')
        self.assertEqual(guard.actions(allowed), {'proxmox-backup-server': '**REMOVE**'})

    def test_unknown_protocol_and_malformed_action_fail_closed(self):
        for value in ('VERSION 3\n', 'VERSION 2\nAPT::Something=value\n',
                      'VERSION 2\n\ninvalid action\n'):
            with self.assertRaises(RuntimeError):
                guard.actions(io.StringIO(value))

    def test_local_package_filename_with_spaces(self):
        stream = io.StringIO('VERSION 2\n\nproxmox-backup-server 1 < 2 /tmp/local packages/server.deb\n')
        self.assertEqual(guard.actions(stream)['proxmox-backup-server'], '/tmp/local packages/server.deb')

    def test_running_restore_blocks_but_queued_backup_does_not(self):
        with tempfile.TemporaryDirectory() as temporary, patch.object(guard, 'active', return_value=False):
            root = Path(temporary)
            queued = root/'phone/queued/run.json'
            queued.parent.mkdir(parents=True)
            queued.write_text('{}')
            with patch.object(guard, 'RUNS', root):
                guard.check_idle()
                running = root/'phone/restore-running/run.json'
                running.parent.mkdir(parents=True)
                running.write_text('{}')
                with self.assertRaisesRegex(RuntimeError, 'backup/restore is running'):
                    guard.check_idle()

    def test_pbs_worker_blocks_update(self):
        with tempfile.TemporaryDirectory() as temporary, patch.object(guard, 'RUNS', Path(temporary)), \
                patch.object(guard, 'active', return_value=True), \
                patch.object(guard, 'run', return_value=subprocess.CompletedProcess([], 0, '[{"upid":"active"}]', '')):
            with self.assertRaisesRegex(RuntimeError, 'PBS tasks are running'):
                guard.check_idle()

    def test_archive_failure_restarts_original_services(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            state = root/'state.json'
            calls = []

            def run(args, check=True):
                calls.append(args)
                if args[0] == 'tar':
                    raise RuntimeError('archive disk full')
                return subprocess.CompletedProcess(args, 0, INSTALLED if args[0] == 'dpkg-query' else '', '')

            with patch.object(guard, 'STATE', state), patch.object(guard, 'CONFIG', root), \
                    patch.object(guard, 'RUNS', root/'runs'), patch.object(guard, 'BACKUPS', root), \
                    patch.object(guard, 'active', return_value=True), patch.object(guard, 'check_idle'), \
                    patch.object(guard.pwd, 'getpwnam', return_value=SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid())), \
                    patch.object(guard, 'run', side_effect=run):
                with self.assertRaisesRegex(RuntimeError, 'disk full'):
                    guard.prepare({'proxmox-backup-client': '/tmp/client.deb'})
            self.assertFalse(state.exists())
            self.assertIn(['systemctl', 'start', *guard.UNITS], calls)

    def test_preflight_flushes_backup_and_aborts_if_archive_sync_fails(self):
        for fail in (False, True):
            with self.subTest(fail=fail), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                state = root/'state.json'
                calls = []
                synced = []
                real_fsync = os.fsync

                def run(args, check=True):
                    calls.append(args)
                    if args[0] == 'tar':
                        Path(args[args.index('-cpf') + 1]).write_bytes(b'fixture archive')
                    return subprocess.CompletedProcess(args, 0, INSTALLED if args[0] == 'dpkg-query' else '', '')

                def fsync(descriptor):
                    path = Path(os.readlink(f'/proc/self/fd/{descriptor}'))
                    synced.append(path)
                    if fail and path.name == 'server-state.tar':
                        raise OSError('archive sync failed')
                    real_fsync(descriptor)

                with patch.object(guard, 'STATE', state), patch.object(guard, 'RUNS', root/'runs'), \
                        patch.object(guard, 'BACKUPS', root), patch.object(guard, 'active', return_value=True), \
                        patch.object(guard, 'check_idle'), patch.object(guard, 'run', side_effect=run), \
                        patch.object(guard.os, 'fsync', side_effect=fsync):
                    changed = {'proxmox-backup-client': '/tmp/client.deb'}
                    if fail:
                        with self.assertRaisesRegex(OSError, 'archive sync failed'):
                            guard.prepare_locked(changed, None)
                    else:
                        guard.prepare_locked(changed, None)
                backup, = root.glob('pbsx-apt-*')
                expected = [backup/'installed-packages.tsv', backup/'server-state.tar']
                if not fail:
                    expected.extend((backup, root))
                    self.assertTrue(synced[-1].name.startswith('.pbsx-update-'))
                self.assertEqual(synced[1:] if fail else synced[1:-1], expected)
                self.assertEqual(state.exists(), not fail)
                self.assertEqual(['systemctl', 'start', *guard.UNITS] in calls, fail)

    def test_failed_repair_preserves_original_recovery_marker(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            state = root/'state.json'
            original = json.dumps({'version': 1, 'units': list(guard.UNITS), 'backup': '/old-backup'})
            state.write_text(original)
            calls = []

            def run(args, check=True):
                calls.append(args)
                if args[0] == 'tar':
                    self.assertEqual(state.read_text(), original)
                    raise OSError('could not write replacement archive')
                return subprocess.CompletedProcess(args, 0, '', '')

            with patch.object(guard, 'STATE', state), patch.object(guard, 'RUNS', root/'runs'), \
                    patch.object(guard, 'BACKUPS', root), patch.object(guard, 'active', return_value=False), \
                    patch.object(guard, 'check_idle'), patch.object(guard, 'run', side_effect=run):
                with self.assertRaisesRegex(OSError, 'replacement archive'):
                    guard.prepare_locked({'proxmox-backup-client': 'client.deb'}, guard.read_state())
            self.assertEqual(state.read_text(), original)
            self.assertFalse(any(args[:2] == ['systemctl', 'start'] for args in calls))

    def test_recovery_defers_half_configured_packages_until_repaired(self):
        for name in ('proxmox-backup-server', 'proxmox-backup-client'):
            with self.subTest(package=name), tempfile.TemporaryDirectory() as temporary:
                state = Path(temporary)/'state.json'
                original = json.dumps({'version': 1, 'units': list(guard.UNITS), 'backup': '/old-backup'})
                state.write_text(original)
                statuses = {'proxmox-backup-server': 'installed', 'proxmox-backup-client': 'installed'}
                statuses[name] = 'half-configured'
                calls = []

                def run(args, check=True):
                    calls.append(args)
                    inventory = ''.join(f'{key}\t{value}\n' for key, value in statuses.items())
                    return subprocess.CompletedProcess(args, 0, inventory if args[0] == 'dpkg-query' else '', '')

                with patch.object(guard, 'STATE', state), patch.object(guard, 'active', return_value=True), \
                        patch.object(guard, 'run', side_effect=run):
                    with self.assertRaisesRegex(RuntimeError, f'needs package repair.*{name}'):
                        guard.resume()
                    self.assertEqual(state.read_text(), original)
                    self.assertFalse(any(args[:2] == ['systemctl', 'start'] for args in calls))
                    statuses[name] = 'installed'
                    guard.resume()
                self.assertFalse(state.exists())
                self.assertIn(['systemctl', 'start', *guard.UNITS], calls)

    def test_recovery_accepts_completed_intentional_removal(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)/'state.json'
            state.write_text(json.dumps({'version': 1, 'units': list(guard.UNITS), 'backup': '/old-backup',
                                         'remove-server': True}))
            inventory = 'proxmox-backup-server\tconfig-files\n'
            with patch.object(guard, 'STATE', state), \
                    patch.object(guard, 'run', return_value=subprocess.CompletedProcess([], 0, inventory, '')) as run:
                guard.resume()
            self.assertFalse(state.exists())
            self.assertEqual(run.call_count, 1)
            self.assertEqual(run.call_args.args[0][0], 'dpkg-query')

    def test_repair_retains_restart_intent_without_starting_broken_binary(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            state = root/'state.json'
            state.write_text(json.dumps({'version': 1, 'units': list(guard.UNITS), 'backup': '/old-backup'}))
            with patch.object(guard, 'STATE', state), patch.object(guard, 'CONFIG', root), \
                    patch.object(guard, 'RUNS', root/'runs'), patch.object(guard, 'BACKUPS', root), \
                    patch.object(guard, 'active', return_value=False), patch.object(guard, 'check_idle'), \
                    patch.object(guard, 'sync_backup'), \
                    patch.object(guard.pwd, 'getpwnam', return_value=SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid())), \
                    patch.object(guard, 'run', return_value=subprocess.CompletedProcess([], 0, '', '')) as run:
                guard.prepare({'proxmox-backup-client': '/tmp/client.deb'})
                self.assertEqual(json.loads(state.read_text())['units'], list(guard.UNITS))
                self.assertFalse(any(call.args[0][:2] == ['systemctl', 'start'] for call in run.call_args_list))

    def test_recovery_rejects_unknown_service(self):
        with tempfile.TemporaryDirectory() as temporary:
            state = Path(temporary)/'state.json'
            state.write_text(json.dumps({'version': 1, 'units': ['unrelated.service'], 'backup': '/tmp/x'}))
            with patch.object(guard, 'STATE', state), self.assertRaisesRegex(RuntimeError, 'Invalid'):
                guard.resume()


if __name__ == '__main__':
    unittest.main()
