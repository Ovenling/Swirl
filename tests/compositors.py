#!/usr/bin/env python3
"""Exercise Swirl in private Wayland compositor sessions.

Use the native-tests devenv profile. Build the requested daemon feature first;
this harness never installs an extension or starts services on the host desktop.
"""
import argparse
import json
from pathlib import Path
import sys
import tempfile
import traceback

sys.path.insert(0, str(Path(__file__).resolve().parent / 'compositors'))
from session import Session


def configure(session):
    directory = session.root / 'config/ing.ovenl.swirl'
    (directory / 'menus').mkdir(parents=True)
    (directory / 'config.toml').write_text('''schemaVersion = 1
defaultMenu = "main"
menuOrder = ["main"]
[theme]
preset = "round"
labels = "none"
shadows = false
centerRadius = 24
[theme.colors]
center = "#dc1e28"
centerBorder = "#dc1e28"
item = "#f0df88"
border = "#f0df88"
''')
    marker = session.root / 'selected-action'
    menu = 'id = "main"\nlabel = "Private compositor test"\n[behavior]\nanchored = true\nclickRequired = true\n'
    for name, angle in [('east', 0), ('south', 90), ('west', 180), ('north', 270)]:
        script = f'from pathlib import Path; Path({str(marker)!r}).write_text({name!r})'
        menu += f'''\n[[items]]
id = "{name}"
label = "{name}"
angle = {angle}
[items.action]
type = "exec"
argv = {json.dumps([sys.executable, '-c', script])}
'''
    (directory / 'menus/main.toml').write_text(menu)
    focused = menu.replace('id = "main"', 'id = "focused"', 1)
    for name in ('east', 'south', 'west', 'north'):
        focused = focused.replace(f'id = "{name}"', f'id = "focused-{name}"')
    focused = focused.replace('[behavior]', '[when]\napplication = "ing.ovenl.swirl.editor"\n[behavior]', 1)
    (directory / 'menus/focused.toml').write_text(focused)
    return marker


def qualify(name, report, binaries, expect_missing_layer_shell=False, editor=None, session_class=Session):
    result = {'compositor': name, 'status': 'failed', 'checks': [], 'centers': []}
    report.mkdir()
    with tempfile.TemporaryDirectory(prefix='swirl-native-comp-', dir='/tmp') as temporary:
        session = session_class(Path(temporary), report)
        try:
            marker = configure(session)
            session.start(name)
            info = session.run(['wayland-info'], check=True).stdout.decode()
            (report / 'wayland-info.txt').write_text(info)
            result['layer_shell'] = 'zwlr_layer_shell_v1' in info
            result['foreign_toplevel'] = 'zwlr_foreign_toplevel_manager_v1' in info
            assert result['layer_shell'] or name == 'gnome', 'Required layer-shell protocol absent'
            if name in ('mangowc', 'labwc', 'wayfire'):
                assert result['foreign_toplevel'], 'Required focused-application protocol absent'
            daemon = session.launch([str(binaries / 'swirld')], 'daemon',
                                    env=session.env | {'WAYLAND_DEBUG': 'client'})

            if expect_missing_layer_shell:
                assert not result['layer_shell'], 'Fixture unexpectedly advertises layer-shell'
                daemon.wait(timeout=5)
                error = (report / 'daemon.log').read_text()
                assert daemon.returncode != 0 and 'does not provide layer-shell' in error, error[-4000:]
                assert 'swirl-gnome' in error and 'ing.ovenl.swirl' in error, error[-4000:]
                assert not (session.root / 'ing.ovenl.swirl/control.sock').exists()
                result['checks'].append('default_build_missing_layer_shell_actionable_no_control_socket')
                result['status'] = 'passed'
                return result

            def cli(*words, success=True):
                response = session.run([str(binaries / 'swirl'), *words])
                assert (response.returncode == 0) == success, (words, response.stdout, response.stderr)
                return response.stdout.decode().strip()

            def ready():
                assert daemon.poll() is None, (report / 'daemon.log').read_text()[-4000:]
                response = session.run([str(binaries / 'swirl'), 'status'])
                return response.returncode == 0 and 'phase=idle' in response.stdout.decode()

            session.wait(ready, 'Swirl daemon not ready')
            result['checks'].append('daemon_ready')

            def hidden():
                session.wait(lambda: 'phase=idle' in cli('status'), 'Menu did not become idle')
                session.wait(lambda: session.center() is None, 'Menu left center pixels after hiding')

            def show_at(x, y):
                # Nested compositors require real motion after pointer entry.
                session.point('move', x - 2, y)
                session.point('move', x, y)
                response = cli('show', 'main')
                assert response.startswith('shown '), response
                session.wait(lambda: 'phase=tracking' in cli('status'), 'Menu did not begin tracking')
                center = session.wait(session.center, 'Menu center pixels missing')
                assert abs(center[0] - x) <= 3 and abs(center[1] - y) <= 3, (center, x, y)
                result['centers'].append({'requested': [x, y], 'rendered': center})
                assert not marker.exists(), 'Opening the overlay unexpectedly ran an action'
                return int(response.split()[1])

            first = show_at(300, 300)
            session.screenshot('opened')
            session.input('key 106 0')  # Right: keyboard selection.
            session.input('key 1 0')  # Escape: cancel without executing.
            hidden()
            assert not marker.exists(), 'Keyboard cancellation ran an action'
            result['checks'].append('native_show_at_pointer_keyboard_navigation_and_escape')

            show_at(300, 300)
            session.input('key 106 0')
            session.input('key 28 0')  # Enter must execute the keyboard-selected east item.
            session.wait(marker.exists, 'Keyboard confirmation did not execute an action')
            assert marker.read_text() == 'east', marker.read_text()
            hidden()
            marker.unlink()
            result['checks'].append('keyboard_direction_and_enter_execute_expected_action')

            previous = first
            for index, (x, y) in enumerate([(440, 360), (270, 240), (480, 280)]):
                invocation = show_at(x, y)
                assert invocation > previous, (previous, invocation)
                previous = invocation
                session.screenshot(f'reopened-{index + 1}')
                session.input('key 1 0')
                hidden()
            result['checks'].append('repeated_show_cancel_uses_fresh_pointer_coordinates')

            show_at(300, 300)
            session.point('move', 450, 300)
            session.point('click', 450, 300)
            session.wait(marker.exists, 'Pointer confirmation did not execute the east action')
            assert marker.read_text() == 'east', marker.read_text()
            hidden()
            result['checks'].append('pointer_selection_executes_expected_action_and_hides')
            marker.unlink()

            peer = session.launch([str(editor or binaries / 'swirl-editor')], 'focused-editor')
            def show_for_editor():
                assert peer.poll() is None, (report / 'focused-editor.log').read_text()[-2000:]
                response = session.run([str(binaries / 'swirl'), 'show', 'focused'])
                return response.returncode == 0
            session.wait(show_for_editor, 'Focused editor application condition never matched')
            session.wait(lambda: 'phase=tracking' in cli('status'), 'Conditional menu did not track')
            session.screenshot('focused-menu')
            session.input('key 1 0')
            session.wait(lambda: 'phase=idle' in cli('status'), 'Conditional menu did not cancel')
            # No click or refocus between requests: the desktop must restore
            # the pre-overlay editor focus for the second fresh match.
            session.wait(show_for_editor, 'Cancelled menu did not restore the editor focus')
            session.wait(lambda: 'phase=tracking' in cli('status'), 'Restored editor focus did not match')
            session.input('key 1 0')
            session.wait(lambda: 'phase=idle' in cli('status'), 'Restored-focus menu did not cancel')
            assert not marker.exists(), 'Conditional menu cancellation ran an action'
            peer.terminate()
            peer.wait(timeout=5)
            session.wait(lambda: session.center() is None, 'Editor did not leave the private output')
            result['checks'].append('focused_application_condition_and_focus_restoration')

            if name == 'gnome':
                show_at(400, 300)
                session.gnome("(await import('resource:///org/gnome/shell/ui/main.js')).sessionMode.pushMode('unlock-dialog')")
                hidden()
                assert daemon.poll() is None, 'Locking stopped the daemon'
                cli('show', 'main', success=False)
                session.gnome("(await import('resource:///org/gnome/shell/ui/main.js')).sessionMode.popMode('unlock-dialog')")
                show_at(400, 300)
                session.input('key 106 0')
                session.input('key 28 0')
                session.wait(marker.exists, 'Unlock did not restore keyboard activation')
                assert marker.read_text() == 'east', marker.read_text()
                hidden()
                marker.unlink()
                result['checks'].append('shell_lock_cancels_rejects_activation_and_unlock_restores_actions')
                show_at(400, 300)
                session.gnome("(await import('resource:///org/gnome/shell/ui/main.js')).extensionManager.disableExtension('ing.ovenl.swirl')")
                daemon.wait(timeout=5)
                assert daemon.returncode != 0, 'Daemon did not fail closed when extension disappeared'
                assert not (session.root / 'ing.ovenl.swirl/control.sock').exists()
                session.wait(lambda: session.center() is None, 'Extension loss left menu pixels visible')
                result['checks'].append('extension_disable_hides_overlay_and_daemon_fails_closed')
            else:
                cli('quit')
                daemon.wait(timeout=5)
                assert daemon.returncode == 0, daemon.returncode
            trace = (report / 'daemon.log').read_text()
            expected_role = '.get_toplevel(' if name == 'gnome' else '.get_layer_surface('
            assert expected_role in trace, f'Native surface role absent: {expected_role}'
            result['checks'].append('native_wayland_surface_role_confirmed')
            result['status'] = 'passed'
        except Exception as error:
            result['error'] = str(error)
            (report / 'failure.txt').write_text(traceback.format_exc())
            try:
                session.screenshot('failure')
            except Exception:
                (report / 'screenshot-error.txt').write_text(traceback.format_exc())
        finally:
            session.close()
            (report / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', default='target/debug')
    parser.add_argument('--editor', help='Path to the source-built swirl-editor for focused-window conditions')
    parser.add_argument('--output', required=True)
    parser.add_argument('--compositor', nargs='+',
                        choices=('sway', 'niri', 'plasma', 'mangowc', 'labwc', 'wayfire', 'gnome'),
                        default=['sway', 'niri', 'plasma', 'mangowc', 'labwc', 'wayfire'])
    parser.add_argument('--expect-missing-layer-shell', action='store_true',
                        help='Check the default build rejects GNOME with an installation diagnostic')
    args = parser.parse_args()
    if args.expect_missing_layer_shell and args.compositor != ['gnome']:
        parser.error('--expect-missing-layer-shell requires --compositor gnome')
    binaries = Path(args.bin_dir).resolve()
    editor = Path(args.editor).resolve() if args.editor else binaries / 'swirl-editor'
    for executable in ('swirld', 'swirl'):
        assert (binaries / executable).is_file(), f'Build {executable} before running native tests'
    if not args.expect_missing_layer_shell:
        assert editor.is_file(), 'Build swirl-editor or supply --editor before running native tests'
    report = Path(args.output).resolve()
    if report.is_relative_to(Path(__file__).resolve().parents[1]):
        parser.error('--output must be outside the project repository')
    report.mkdir(parents=True, exist_ok=False)
    results = []
    for name in args.compositor:
        if name == 'mangowc':
            from compositor_vm import qualify_mangowc_vm
            result = qualify_mangowc_vm(report / name, binaries, editor)
        else:
            result = qualify(name, report / name, binaries, args.expect_missing_layer_shell, editor)
        results.append(result)
        print(json.dumps(result), flush=True)
    (report / 'results.json').write_text(json.dumps(results, indent=2) + '\n')
    raise SystemExit(0 if all(result['status'] == 'passed' for result in results) else 1)


if __name__ == '__main__':
    main()
