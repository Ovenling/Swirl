"""Safety and deadline checks for private compositor fixtures (no compositor)."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from session import CENTER_COLOR, Session, color_bounds, isolated_environment
from kwin import assert_private


class PrivateSessionTests(unittest.TestCase):
    def test_inherited_host_endpoints_and_saved_data_are_discarded(self):
        source = {
            'DISPLAY': ':0', 'WAYLAND_DISPLAY': 'host-wayland', 'WAYLAND_SOCKET': '4',
            'SWAYSOCK': '/run/user/1000/sway.sock', 'NIRI_SOCKET': '/run/user/1000/niri.sock',
            'HYPRLAND_INSTANCE_SIGNATURE': 'host', 'DBUS_SESSION_BUS_ADDRESS': 'host-bus',
            'MANGO_SOCKET': '/run/user/1000/mango.sock', 'LABWC_PID': '123',
            'WAYFIRE_SOCKET': '/run/user/1000/wayfire.sock',
            'DBUS_SYSTEM_BUS_ADDRESS': 'system-bus', 'SWIRL_GAMEPAD': '1',
            'QT_PLUGIN_PATH': '/home/user/qt', 'HOME': '/home/user',
            'XDG_DATA_DIRS': '/home/user/.local/share:/nix/store/package/share:/usr/share',
            'PATH': '/nix/store/tools/bin', 'SWIRL_FONT': '/nix/store/fonts/font.ttf',
        }
        env = isolated_environment(source, Path('/tmp/swirl-native-comp-unit'))
        for name in ('DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'SWAYSOCK', 'NIRI_SOCKET',
                     'HYPRLAND_INSTANCE_SIGNATURE', 'DBUS_SESSION_BUS_ADDRESS',
                     'DBUS_SYSTEM_BUS_ADDRESS', 'SWIRL_GAMEPAD', 'QT_PLUGIN_PATH',
                     'MANGO_SOCKET', 'LABWC_PID', 'WAYFIRE_SOCKET'):
            self.assertNotIn(name, env)
        for name in ('HOME', 'XDG_RUNTIME_DIR', 'XDG_CONFIG_HOME', 'XDG_CONFIG_DIRS',
                     'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'XDG_STATE_HOME'):
            self.assertTrue(env[name].startswith('/tmp/swirl-native-comp-unit'))
        self.assertEqual(env['XDG_DATA_DIRS'], '/nix/store/package/share')
        self.assertEqual(env['SWIRL_FONT'], source['SWIRL_FONT'])
        self.assertEqual(source['DBUS_SESSION_BUS_ADDRESS'], 'host-bus')

    def test_partial_helper_line_has_a_deadline(self):
        read, write = os.pipe()
        try:
            os.write(write, b'partial')
            with os.fdopen(read, 'rb') as stream:
                with self.assertRaisesRegex(AssertionError, 'timed out'):
                    Session.line(stream, timeout=.05)
        finally:
            os.close(write)

    def test_closed_helper_stream_fails_immediately(self):
        read, write = os.pipe()
        os.close(write)
        with os.fdopen(read, 'rb') as stream:
            with self.assertRaisesRegex(AssertionError, 'closed'):
                Session.line(stream)

    def test_marker_bounds_reject_sparse_background_matches(self):
        pixels = [(0, 0, 0)] * 400
        pixels[40] = CENTER_COLOR
        self.assertIsNone(color_bounds(pixels, 20))
        for y in range(5, 15):
            for x in range(4, 14):
                pixels[y * 20 + x] = CENTER_COLOR
        pixels[40] = (0, 0, 0)
        self.assertEqual(color_bounds(pixels, 20), (4, 5, 14, 15))

    def test_private_directories_are_created(self):
        with tempfile.TemporaryDirectory() as root:
            session = Session(Path(root), Path(root))
            for name in ('config', 'data', 'cache', 'state', 'system-config'):
                self.assertTrue((Path(root) / name).is_dir())
            session.close()

    def test_kwin_helpers_refuse_host_bus_even_with_test_marker(self):
        with patch.dict(os.environ, {
            'SWIRL_PRIVATE_COMPOSITOR_TEST': '1',
            'XDG_RUNTIME_DIR': '/tmp/swirl-native-comp-owned',
            'WAYLAND_DISPLAY': 'swirl-plasma',
            'DBUS_SESSION_BUS_ADDRESS': 'unix:path=/run/user/1000/bus',
        }, clear=True):
            with self.assertRaisesRegex(RuntimeError, 'owned Swirl'):
                assert_private()

    def test_kwin_helpers_accept_only_the_owned_session(self):
        with patch.dict(os.environ, {
            'SWIRL_PRIVATE_COMPOSITOR_TEST': '1',
            'XDG_RUNTIME_DIR': '/tmp/swirl-native-comp-owned',
            'WAYLAND_DISPLAY': 'swirl-plasma',
            'DBUS_SESSION_BUS_ADDRESS': 'unix:path=/tmp/swirl-native-comp-owned/session-bus',
        }, clear=True):
            assert_private()


if __name__ == '__main__':
    unittest.main()
