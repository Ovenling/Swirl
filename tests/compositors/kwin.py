"""Owned KWin virtual-backend controls; never connect to the host desktop."""
import asyncio
import os
from pathlib import Path


def assert_private():
    root = os.environ.get('XDG_RUNTIME_DIR', '')
    if (os.environ.get('SWIRL_PRIVATE_COMPOSITOR_TEST') != '1'
            or not root.startswith('/tmp/swirl-native-comp-')
            or not os.environ.get('DBUS_SESSION_BUS_ADDRESS', '').startswith('unix:path=' + root + '/')
            or os.environ.get('WAYLAND_DISPLAY') != 'swirl-plasma'):
        raise RuntimeError('KWin controls require an owned Swirl test session')


async def call(bus, path, interface, member, signature='', body=None):
    from dbus_next import Message, MessageType
    reply = await asyncio.wait_for(bus.call(Message(
        destination='org.kde.KWin', path=path, interface=interface, member=member,
        signature=signature, body=body or [])), 5)
    if reply.message_type == MessageType.ERROR:
        raise RuntimeError(f'Private KWin {member}: {reply.error_name}: {reply.body}')
    return reply


async def input_driver():
    from dbus_next.aio import MessageBus
    assert_private()
    bus = await asyncio.wait_for(MessageBus(negotiate_unix_fd=True).connect(), 5)
    try:
        reply = await call(bus, '/org/kde/KWin/EIS/RemoteDesktop', 'org.kde.KWin.EIS.RemoteDesktop',
                           'connectToEIS', 'i', [3])
        fd = reply.unix_fds[reply.body[0]]
        helper = Path(__file__).resolve().parents[2] / 'target/compositor-input/native-ei'
        process = await asyncio.create_subprocess_exec(str(helper), str(fd), pass_fds=(fd,))
        os.close(fd)
        # KWin ties its EIS context to this live D-Bus owner.
        return await process.wait()
    finally:
        bus.disconnect()


if __name__ == '__main__':
    import sys
    if sys.argv[1:] == ['input']:
        raise SystemExit(asyncio.run(input_driver()))
    raise SystemExit('Expected input')
