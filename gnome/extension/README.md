# Swirl companion extension

The optional `gnome` daemon feature uses this GNOME Shell 50 extension. Install
the extension files under `ing.ovenl.swirl` and enable the extension explicitly;
development and verification do not change the running desktop. The service is
`org.ovenling.Swirl1` at `/org/ovenling/Swirl1`, bridge version 1.

Every request resolves the real unique D-Bus sender's Unix PID with a bounded,
cancellable lookup. Before registering, the daemon checks that the extension's
unique bus owner has the same Unix PID as its actual connected Wayland server.
A different GNOME session on a shared bus is rejected before any token is sent.
Registered native windows must have the caller's PID, the exact
`ing.ovenl.swirl.gnome` app ID, and a
`swirl:<session UUID>:<surface UUID>` title. IDs use canonical lowercase UUID
spelling. Limits are 16 sessions, 64 surfaces per session, and 64 pending
authentication calls. One native window may claim each registered surface.

`Snapshot` captures the pointer, containing monitor connector and logical
geometry, fractional scale, and active application before Swirl maps any window.
The daemon registers desired bounds using `Place` before mapping a transparent
preparation buffer. It must poll until the extension confirms the exact committed
frame and completion of any pre-existing Shell map animation. Owned roots use
the DOCK role to avoid panel workarea constraints and remain in Mutter's native
window group above ordinary application windows. GNOME panels and system UI stay
above Swirl. The keyboard-capable primary root requests focus once
when ready; passive output blockers never request focus. Hiding a menu releases
and destroys its roots; revoked roots cannot be reused. Keyboard navigation uses
the primary window's native focus. GNOME's desktop shortcuts remain available
while Swirl is open.

After the first visible frame is presented, the daemon repeats `Place` for its
roots. This queues a native layout refresh so Mutter 50's pointer picking sees
the newly committed input region instead of the empty preparation region.
Native actor parenting and pointer coordinates are preserved.

Locking revokes and hides surfaces while retaining the authenticated daemon
registration. `Ping` renews that registration and returns whether the session is
locked or its surfaces were withdrawn during a lock since the previous heartbeat.
This preserves cancellation even when lock and unlock fall between heartbeats.
The daemon cancels its active invocation and remains idle until unlock;
old roots remain permanently revoked. `Snapshot` and `Place` return the
recoverable `org.ovenling.Swirl1.Locked` error while locked or when authentication
crosses a lock transition. `Release` of an already-revoked surface is idempotent.
The extension remains loaded in `unlock-dialog` to withdraw surfaces immediately.

Explicit release, owner disconnect, expired heartbeat, extension disable, and
internal failure still revoke the applicable registrations before inhibiting and
hiding owned windows. The daemon pins the unique extension owner and treats
extension loss or authentication failure as permanent. Client bus
connection/authentication and individual calls have 500 ms bounds; PID lookup
has a 400 ms bound. The client renews its lease at least every 500 ms while
healthy. An unrenewed session expires after three seconds, checked every 250 ms.

Run isolated authorization, lifecycle and placement policy checks from the root:

```sh
devenv --profile native-tests shell -- bash tests/gnome/run.sh
devenv shell -- cargo test -p swirl-daemon --features gnome gnome::tests --locked
```

Set `GJS=/absolute/path/to/gjs` if GJS is outside PATH. The JavaScript suite uses
GJS and `dbus-run-session`; Rust bridge tests use `dbus-daemon`. All bus tests
own private buses and never connect to the desktop bus. They do not qualify native
keyboard delivery, actor stacking or physical monitor behavior. The animation
hook depends on Shell 50 internals; it needs native
qualification when the supported Shell version changes.
