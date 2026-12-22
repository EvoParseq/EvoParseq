"""Supply a virtual seat only to the disposable CI compositor on a private bus."""
import os
import subprocess
import sys
from gi.repository import Gio, GLib

if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("WAYLAND_DISPLAY") != "wayland-0":
    raise RuntimeError("The virtual input fixture requires the GitHub runner")

bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
service = "org.gnome.Mutter.RemoteDesktop"
root = "/org/gnome/Mutter/RemoteDesktop"


def call(path, interface, method, parameters=None):
    return bus.call_sync(service, path, interface, method, parameters, None,
                         Gio.DBusCallFlags.NONE, 5000, None)


# Require this runner's new compositor, never another desktop on the bus.
owner = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus",
                      "org.freedesktop.DBus", "GetConnectionUnixProcessID",
                      GLib.Variant("(s)", (service,)), None,
                      Gio.DBusCallFlags.NONE, 5000, None).unpack()[0]
if owner != int(sys.argv[1]):
    raise RuntimeError("Unexpected compositor owner")

session = call(root, service, "CreateSession").unpack()[0]
interface = service + ".Session"
call(session, interface, "Start")
try:
    # Mutter creates the virtual devices lazily. Initialize them before any
    # test surface exists so these events cannot reach an application.
    call(session, interface, "NotifyPointerMotionRelative", GLib.Variant("(dd)", (1.0, 1.0)))
    for pressed in (True, False):
        call(session, interface, "NotifyKeyboardKeysym", GLib.Variant("(ub)", (65307, pressed)))
    # Round-trip to the private service after creation.
    call(root, "org.freedesktop.DBus.Peer", "Ping")
    sys.exit(subprocess.call(sys.argv[2:]))
finally:
    call(session, interface, "Stop")
