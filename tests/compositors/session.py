"""Owned native compositor fixtures, adapted from Ovenling's desktop tests.

All runtime dependencies are local to Swirl. No fixture connects to the host
Wayland display, D-Bus, saved settings, or installed Swirl daemon.
"""
from contextlib import suppress
import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess
import time

PROJECT = Path(__file__).resolve().parents[2]
WIDTH, HEIGHT = 800, 600
CENTER_COLOR = (220, 30, 40)


def isolated_environment(source, root):
    env = dict(source)
    for key in tuple(env):
        if key.startswith(('DBUS_', 'WLR_', 'HYPRLAND_', 'SWAY', 'NIRI_', 'QT_', 'KWIN_',
                           'MANGO_', 'LABWC_', 'WAYFIRE_')) or key in (
            'DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'XAUTHORITY',
            'XDG_SESSION_ID', 'XDG_SEAT', 'XDG_VTNR', 'XDG_ACTIVATION_TOKEN',
            'SESSION_MANAGER', 'NOTIFY_SOCKET', 'AT_SPI_BUS_ADDRESS', 'GBM_BACKEND',
            'DESKTOP_SESSION', 'GDK_BACKEND', 'GDK_SCALE', 'GDK_DPI_SCALE',
            'WAYLAND_DEBUG', 'SWIRL_GAMEPAD',
        ):
            env.pop(key, None)
    # Keep immutable package resources, excluding the user's saved data.
    package_data = [path for path in env.get('XDG_DATA_DIRS', '').split(':')
                    if path.startswith('/nix/store/')]
    env.update(
        HOME=str(root), XDG_RUNTIME_DIR=str(root), XDG_CONFIG_HOME=str(root / 'config'),
        XDG_CONFIG_DIRS=str(root / 'system-config'), XDG_CACHE_HOME=str(root / 'cache'),
        XDG_DATA_HOME=str(root / 'data'), XDG_DATA_DIRS=':'.join(package_data),
        XDG_STATE_HOME=str(root / 'state'), XDG_SESSION_TYPE='wayland',
        XDG_CURRENT_DESKTOP='', GSETTINGS_BACKEND='memory', GTK_USE_PORTAL='0',
        GIO_USE_VFS='local', GIO_USE_VOLUME_MONITOR='unix',
        QT_QPA_PLATFORM='wayland', QT_FORCE_STDERR_LOGGING='1',
        LIBGL_ALWAYS_SOFTWARE='1', GALLIUM_DRIVER='llvmpipe', LP_NUM_THREADS='2',
        LIBSEAT_BACKEND='none', SWIRL_PRIVATE_COMPOSITOR_TEST='1',
    )
    if mesa := env.get('SWIRL_TEST_MESA'):
        env['__EGL_VENDOR_LIBRARY_FILENAMES'] = str(Path(mesa) / 'share/glvnd/egl_vendor.d/50_mesa.json')
        env['LIBGL_DRIVERS_PATH'] = str(Path(mesa) / 'lib/dri')
    return env


def color_bounds(pixels, width, color=CENTER_COLOR):
    points = [(offset % width, offset // width) for offset, pixel in enumerate(pixels)
              if tuple(pixel) == color]
    # Reject individual matching wallpaper pixels; the center is an opaque disc.
    if len(points) < 100:
        return None
    return (min(x for x, _ in points), min(y for _, y in points),
            max(x for x, _ in points) + 1, max(y for _, y in points) + 1)


class Session:
    def __init__(self, root, report):
        self.root, self.report = root, report
        self.env = isolated_environment(os.environ, root)
        self.processes, self.logs, self.critical = [], [], []
        self.name = None
        self.inputs = None
        for name in ('config', 'data', 'cache', 'state', 'system-config'):
            (root / name).mkdir(exist_ok=True)

    def launch(self, command, tag, **kwargs):
        log = (self.report / (tag + '.log')).open('wb')
        self.logs.append(log)
        process = subprocess.Popen(command, env=kwargs.pop('env', self.env),
                                   stdout=kwargs.pop('stdout', log), stderr=log,
                                   start_new_session=True, **kwargs)
        self.processes.append(process)
        return process

    @staticmethod
    def line(stream, timeout=10):
        # Bound partial lines as well as the first readable byte.
        deadline = time.monotonic() + timeout
        line = bytearray()
        while True:
            remaining = deadline - time.monotonic()
            assert remaining > 0 and select.select([stream], [], [], remaining)[0], 'Native helper response timed out'
            byte = os.read(stream.fileno(), 1)
            assert byte, 'Native helper closed its response stream'
            if byte == b'\n':
                break
            line.extend(byte)
            assert len(line) <= 65536, 'Native helper response exceeds limit'
        result = line.decode().strip()
        assert result, 'Native helper returned an empty response'
        return result

    def run(self, command, **kwargs):
        return subprocess.run(command, env=kwargs.pop('env', self.env),
                              capture_output=True, timeout=15, **kwargs)

    def wait(self, predicate, message, timeout=20):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            for process in self.critical:
                assert process.poll() is None, f'Private compositor exited ({process.returncode}): {message}'
            value = predicate()
            if value:
                return value
            time.sleep(.05)
        raise AssertionError(message)

    def start(self, name):
        self.name = name
        bus_config = self.root / 'session-bus.conf'
        # Deliberately omit service directories and systemd activation.
        bus_config.write_text(
            '<busconfig><type>session</type><listen>unix:path=' + str(self.root / 'session-bus') +
            '</listen><auth>EXTERNAL</auth><policy context="default">'
            '<allow send_destination="*"/><allow receive_sender="*"/>'
            '<allow own="*"/></policy></busconfig>')
        bus = self.launch(['dbus-daemon', '--config-file=' + str(bus_config), '--nofork', '--print-address=1'],
                          'session-bus', stdout=subprocess.PIPE)
        self.env['DBUS_SESSION_BUS_ADDRESS'] = self.line(bus.stdout)
        assert self.env['DBUS_SESSION_BUS_ADDRESS'].startswith('unix:path=' + str(self.root))
        self.env['DBUS_SYSTEM_BUS_ADDRESS'] = self.env['DBUS_SESSION_BUS_ADDRESS']
        if name == 'gnome':
            self.start_gnome()
            return
        if name == 'plasma':
            self.start_plasma()
            return

        config = self.root / 'sway.conf'
        config.write_text(
            'xwayland disable\nseat seat0 fallback true\ndefault_border none\n'
            'focus_follows_mouse no\n'
            f'output HEADLESS-1 mode {WIDTH}x{HEIGHT} position 0 0 bg #285078 solid_color\n' +
            ('for_window [app_id=".*"] fullscreen enable\n' if name != 'sway' else ''))
        parent_env = self.env | dict(WLR_BACKENDS='headless', WLR_HEADLESS_OUTPUTS='1',
                                     WLR_RENDERER='pixman', WLR_LIBINPUT_NO_DEVICES='1')
        parent = self.launch(['sway', '--unsupported-gpu', '--config', str(config)], 'sway', env=parent_env)
        self.critical.append(parent)
        self.wait(lambda: list(self.root.glob('wayland-*.lock')) and list(self.root.glob('sway-ipc.*.sock')),
                  'Private Sway socket missing')
        self.env['WAYLAND_DISPLAY'] = next(self.root.glob('wayland-*.lock')).name.removesuffix('.lock')
        self.env['SWAYSOCK'] = str(next(self.root.glob('sway-ipc.*.sock')))
        self.parent_env = self.env.copy()
        self.inputs = self.launch([str(PROJECT / 'target/compositor-input/native-input')], 'input', env=self.parent_env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        assert self.line(self.inputs.stdout) == 'ready'
        if name == 'sway':
            self.env['XDG_CURRENT_DESKTOP'] = 'sway'
            return

        # Never expose the outer Sway's IPC to the nested desktop's daemon.
        self.env.pop('SWAYSOCK')
        if name == 'niri':
            self.env['XDG_CURRENT_DESKTOP'] = 'niri'
            config = self.root / 'niri.kdl'
            config.write_text('animations { off; }\nhotkey-overlay { skip-at-startup; }\n'
                              'output "winit" { scale 1; }\n')
            before = set(self.root.glob('wayland-*.lock'))
            process = self.launch(['niri', '--config', str(config)], 'niri')
            self.critical.append(process)
            display = self.wait(lambda: next(iter(set(self.root.glob('wayland-*.lock')) - before), None),
                                'Private Niri socket missing')
            self.env['WAYLAND_DISPLAY'] = display.name.removesuffix('.lock')
            self.env['NIRI_SOCKET'] = str(self.wait(lambda: next(self.root.glob('niri.*.sock'), None),
                                                  'Niri IPC socket missing'))
        elif name in ('mangowc', 'labwc', 'wayfire'):
            self.env.update(WLR_BACKENDS='wayland', WLR_WL_OUTPUTS='1',
                            WLR_RENDERER_FORCE_SOFTWARE='1',
                            WLR_RENDERER='gles2' if name == 'mangowc' else 'pixman')
            if name == 'mangowc':
                self.env['XDG_CURRENT_DESKTOP'] = 'mango'
                config = self.root / 'mango.conf'
                config.write_text('animations=1\nlayer_animations=1\nblur=0\nblur_layer=0\n'
                                  'shadows=0\nlayer_shadows=0\nborder_radius=0\n' +
                                  (PROJECT / 'data/mangowc/swirl.conf').read_text())
                command = ['mango', '-c', str(config)]
            elif name == 'labwc':
                self.env.update(XDG_CURRENT_DESKTOP='labwc', LABWC_UPDATE_ACTIVATION_ENV='0')
                config = self.root / 'config/labwc'
                config.mkdir()
                (config / 'rc.xml').write_text('<labwc_config><core><decoration>client</decoration></core></labwc_config>\n')
                # Explicit empty scripts prevent fallback desktop autostart.
                for script in ('autostart', 'shutdown', 'environment'):
                    (config / script).write_text('')
                command = ['labwc', '--config-dir', str(config)]
            else:
                self.env['XDG_CURRENT_DESKTOP'] = 'Wayfire'
                config = self.root / 'wayfire.ini'
                config.write_text('[core]\nplugins = place foreign-toplevel\nxwayland = false\n'
                                  'vwidth = 1\nvheight = 1\n[autostart]\nautostart_wf_shell = false\n')
                command = ['wayfire', '--config', str(config)]
            before = set(self.root.glob('wayland-*.lock'))
            # These optional compositors have their own nixpkgs pin. Let their
            # RPATHs select matching libraries instead of the app's toolchain.
            compositor_env = self.env.copy()
            compositor_env.pop('LD_LIBRARY_PATH', None)
            if mesa := compositor_env.get('SWIRL_TEST_NATIVE_MESA'):
                compositor_env['__EGL_VENDOR_LIBRARY_FILENAMES'] = str(Path(mesa) / 'share/glvnd/egl_vendor.d/50_mesa.json')
                compositor_env['LIBGL_DRIVERS_PATH'] = str(Path(mesa) / 'lib/dri')
            process = self.launch(command, name, env=compositor_env)
            self.critical.append(process)
            display = self.wait(lambda: next(iter(set(self.root.glob('wayland-*.lock')) - before), None),
                                name + ' socket missing')
            self.env['WAYLAND_DISPLAY'] = display.name.removesuffix('.lock')
            self.run(['wayland-info'], check=True)
        else:
            raise ValueError(name)

    def start_plasma(self):
        # Nested KWin puts presentation feedback on its fully covered parent
        # surface; host compositors discard that feedback. Use KWin's own
        # virtual output so Swirl still has to prove real presentation.
        self.env['XDG_CURRENT_DESKTOP'] = 'KDE'
        desktop = Path(self.env['SWIRL_TEST_PLASMA_DESKTOP'])
        self.env['XDG_DATA_DIRS'] = str(desktop / 'share') + ':' + self.env['XDG_DATA_DIRS']
        self.env['QML_IMPORT_PATH'] = str(desktop / 'lib/qt-6/qml')
        (self.root / 'config/kwinrc').write_text('[Compositing]\nAnimationSpeed=0\n')
        process = self.launch([
            'bwrap', '--die-with-parent', '--ro-bind', '/', '/', '--dev', '/dev', '--proc', '/proc',
            '--bind', str(self.root), str(self.root), 'kwin_wayland', '--virtual',
            '--socket', 'swirl-plasma', '--width', str(WIDTH), '--height', str(HEIGHT),
            '--no-lockscreen', '--no-global-shortcuts', '--no-kactivities'], 'kwin',
            env=self.env | {'QT_QPA_PLATFORM': 'offscreen',
                            'LD_PRELOAD': str(PROJECT / 'target/compositor-input/observe-qpainter.so')})
        self.critical.append(process)
        self.wait(lambda: (self.root / 'swirl-plasma').is_socket(), 'KWin socket missing')
        self.env['WAYLAND_DISPLAY'] = 'swirl-plasma'
        self.run(['wayland-info'], check=True)
        self.env.update(KDE_FULL_SESSION='true', KDE_SESSION_VERSION='6')
        self.critical.append(self.launch([self.env['SWIRL_TEST_KACTIVITYMANAGERD']], 'kactivitymanagerd'))
        self.critical.append(self.launch(['plasmashell', '--no-respawn'], 'plasmashell'))
        self.inputs = self.launch(['python3', str(PROJECT / 'tests/compositors/kwin.py'), 'input'], 'input',
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        assert self.line(self.inputs.stdout) == 'ready'

    def gnome(self, source, check=True):
        result = self.run(['gjs', '-m', str(PROJECT / 'tests/compositors/gnome-control.js'), 'eval',
                           '(async()=>(' + source + '))()'])
        if check:
            assert result.returncode == 0, result.stderr.decode()
            return json.loads(result.stdout)
        return result.returncode == 0

    def start_gnome(self):
        self.env['XDG_CURRENT_DESKTOP'] = 'GNOME'
        shutil.copytree(PROJECT / 'gnome/extension', self.root / 'data/gnome-shell/extensions/ing.ovenl.swirl')
        (self.root / 'background.ppm').write_bytes(b'P6\n1 1\n255\n' + bytes((40, 80, 120)))
        process = self.launch([
            'bwrap', '--die-with-parent', '--ro-bind', '/', '/', '--dev', '/dev', '--proc', '/proc',
            '--bind', str(self.root), str(self.root), 'gnome-shell', '--headless', '--wayland', '--no-x11',
            f'--virtual-monitor={WIDTH}x{HEIGHT}', '--wayland-display=swirl-gnome', '--unsafe-mode'], 'gnome-shell')
        self.critical.append(process)
        self.wait(lambda: (self.root / 'swirl-gnome').is_socket(), 'GNOME socket missing')
        self.env['WAYLAND_DISPLAY'] = 'swirl-gnome'
        self.parent_env = self.env.copy()
        self.wait(lambda: self.gnome('true', check=False), 'Private GNOME Shell D-Bus missing', timeout=30)
        self.wait(lambda: self.gnome("(await import('resource:///org/gnome/shell/ui/main.js')).layoutManager._startingUp===false"),
                  'Private GNOME Shell startup did not complete', timeout=30)
        self.gnome('''(async()=>{
            const {default:Clutter}=await import('gi://Clutter');
            const Main=await import('resource:///org/gnome/shell/ui/main.js');
            const settings=new Gio.Settings({schema_id:'org.gnome.desktop.interface'});
            settings.set_boolean('enable-animations',false);
            settings.set_boolean('enable-hot-corners',false);
            const bg=new Gio.Settings({schema_id:'org.gnome.desktop.background'});
            for(const key of ['picture-uri','picture-uri-dark'])
                bg.set_string(key,'file://'+GLib.getenv('HOME')+'/background.ppm');
            Main.overview.hide();
            const seat=global.stage.get_context().get_backend().get_default_seat();
            global._swirlPointer=seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
            global._swirlKeyboard=seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
            global._swirlPointer.notify_absolute_motion(GLib.get_monotonic_time(),400,300);
            Main.extensionManager.enableExtension('ing.ovenl.swirl');
            return true;
        })()''')
        self.wait(lambda: self.gnome("!(await import('resource:///org/gnome/shell/ui/main.js')).overview.visible"),
                  'GNOME overview remained open')
        self.wait(lambda: self.gnome("(await import('resource:///org/gnome/shell/ui/main.js')).extensionManager.lookup('ing.ovenl.swirl')?.state===1"),
                  'Private Swirl extension did not enable')

    def input(self, command):
        words = command.split()
        if self.name == 'gnome':
            prefix = "const {default:C}=await import('gi://Clutter');const t=GLib.get_monotonic_time();"
            if words[0] == 'key':
                code = int(words[1])
                action = f'global._swirlKeyboard.notify_key(t,{code},C.KeyState.PRESSED);'
                action += f'global._swirlKeyboard.notify_key(t+1000,{code},C.KeyState.RELEASED);'
            elif words[0] in ('move', 'click'):
                x, y = map(int, words[1:3])
                action = f'global._swirlPointer.notify_absolute_motion(t,{x},{y});'
                if words[0] == 'click':
                    action += 'global._swirlPointer.notify_button(t+1000,1,C.ButtonState.PRESSED);'
                    action += 'global._swirlPointer.notify_button(t+2000,1,C.ButtonState.RELEASED);'
            else:
                raise ValueError(command)
            self.gnome('(async()=>{' + prefix + action + 'return true;})()')
        else:
            self.inputs.stdin.write(command + '\n')
            self.inputs.stdin.flush()
            assert self.line(self.inputs.stdout) == 'ok', command
        time.sleep(.12)

    def point(self, action, x, y):
        self.input(f'{action} {x} {y} {WIDTH} {HEIGHT}')

    def screenshot(self, name):
        from PIL import Image
        path = self.report / (name + '.png')
        if self.name == 'gnome':
            temporary = self.root / 'screenshot.png'
            temporary.unlink(missing_ok=True)
            self.run(['gjs', '-m', str(PROJECT / 'tests/compositors/gnome-control.js'), 'screenshot', str(temporary)], check=True)
            shutil.copyfile(temporary, path)
        elif self.name == 'plasma':
            self.wait(lambda: (self.root / 'kwin-frame.png').is_file(), 'Private KWin software frame missing')
            shutil.copyfile(self.root / 'kwin-frame.png', path)
        else:
            self.run(['grim', '-s', '1', str(path)], env=self.parent_env, check=True)
        with Image.open(path) as image:
            assert image.size == (WIDTH, HEIGHT), image.size
            return image.convert('RGB')

    def center(self):
        image = self.screenshot('latest')
        bounds = color_bounds(image.getdata(), image.width)
        return ((bounds[0] + bounds[2] - 1) / 2, (bounds[1] + bounds[3] - 1) / 2) if bounds else None

    def close(self):
        for process in reversed(self.processes):
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGTERM)
            with suppress(subprocess.TimeoutExpired):
                process.wait(timeout=1)
            # Descendants may outlive their leader, so always signal its group.
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)
            for stream in (process.stdin, process.stdout):
                if stream is not None:
                    stream.close()
        self.processes.clear()
        for log in self.logs:
            log.close()
        self.logs.clear()
