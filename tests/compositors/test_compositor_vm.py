"""Bounds on the private MangoWC virtual machine; these tests do not boot it."""
from pathlib import Path
import resource
import subprocess
import sys
import tempfile
import unittest

import compositor_vm


class VirtualMachineBoundsTests(unittest.TestCase):
    def command(self, report):
        return compositor_vm.qemu_command(report, {
            'SWIRL_TEST_VM_QEMU': '/nix/store/test-qemu/bin/qemu-system-x86_64',
            'SWIRL_TEST_VM_KERNEL': '/nix/store/test-kernel',
        })

    def test_network_disabled_and_only_store_and_owned_work_exported(self):
        with tempfile.TemporaryDirectory() as temporary:
            report = Path(temporary)
            (report / 'work').mkdir()
            command = self.command(report)
            exports = [command[index + 1] for index, word in enumerate(command) if word == '-virtfs']
            self.assertEqual(exports, [
                'local,path=/nix/store,mount_tag=store,security_model=none,readonly=on',
                f'local,path={report}/work,mount_tag=work,security_model=none',
            ])
            self.assertEqual(command[command.index('-nic') + 1], 'none')
            self.assertEqual(command[command.index('-machine') + 1], 'q35,accel=tcg')
            self.assertNotIn('-enable-kvm', command)

    def test_work_export_cannot_follow_an_external_symlink(self):
        with tempfile.TemporaryDirectory() as temporary:
            report = Path(temporary) / 'report'
            report.mkdir()
            (report / 'work').symlink_to(Path(temporary))
            with self.assertRaisesRegex(ValueError, 'owned work directory'):
                self.command(report)

    def test_export_options_cannot_be_injected_through_report_path(self):
        with self.assertRaisesRegex(ValueError, 'comma'):
            self.command(Path('/tmp/swirl-test,readonly=off'))

    def test_raw_report_cannot_be_written_inside_the_repository(self):
        with self.assertRaisesRegex(ValueError, 'outside the project repository'):
            self.command(Path(__file__).resolve().parents[2] / 'target/vm-report')

    def test_qemu_memory_lock_limit_applies_only_to_child_process(self):
        parent_limit = resource.getrlimit(resource.RLIMIT_MEMLOCK)
        command = compositor_vm.qemu_process_command([
            sys.executable, '-c',
            'import resource; print(resource.getrlimit(resource.RLIMIT_MEMLOCK))',
        ], {'SWIRL_TEST_VM_PRLIMIT': 'prlimit'})
        child_limit = subprocess.check_output(command, text=True).strip()
        self.assertEqual(child_limit, '(0, 0)')
        self.assertEqual(resource.getrlimit(resource.RLIMIT_MEMLOCK), parent_limit)


if __name__ == '__main__':
    unittest.main()
