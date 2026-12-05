# Changelog

This file lists the changes in each release. The builds are available on the
[releases page](https://github.com/ameleo/ameleo-display-agent-linux/releases).

## 0.2.0 — 2026-12-05

This release follows the Windows agent 0.4.2: protocol 0.4.0, the user's consent before someone
else views or controls the session, and a sandbox for the client cameras' decoder.

- **Protocol 0.4.0:** the agent moves to zbus 6 and ameleo-display-protocol 0.4.0, as the
  Windows agent did.
- **Client gone:** `Agent1.Reset` now returns only once the session agents dropped the host
  session's state, and it locks the user's session even if it already seemed locked, so that a
  stale state never leaves the session open behind a client that went away. `Agent1` calls are
  handled one at a time, so no call overtakes a reset.
- **Consent:** before someone else watches the session or takes control of it, the user in front
  of the screen is asked, with a notification that defaults to no; while it lasts, a
  notification says who sees or controls the session, with a way to stop it, and a border runs
  around the screens (`fr.ameleo.Agent.Consent1`). The GNOME Shell extension draws the border
  on GNOME, and now accepts GNOME 50.
- **Camera decoder sandbox:** the H.264 stream of each client camera is decoded in its own
  child process, which locks itself down before it reads the stream (Landlock, seccomp, no new
  privileges, resource limits). The agent checks what it sends back, and replaces a decoder
  that crashes or takes more than 2 seconds for a frame.

## 0.1.0 — 2026-11-15

The first release: a Linux guest agent for QEMU `-display dbus`, written in Rust, which replaces
spice-vdagent and implements
[ameleo-display-protocol](https://github.com/ameleo/ameleo-display-protocol) 0.1.0. It talks to
the host over one virtio-serial port, with a peer-to-peer D-Bus session and one versioned D-Bus
interface per feature. A system daemon owns the port and the pointer; a session agent in each
Wayland session (GNOME, Plasma or wlroots) handles the user's desktop.

- **Mouse:** absolute positioning on several monitors, with HiDPI and fractional scaling, five
  buttons, both wheels and high resolution scrolling.
- **Clipboard:** text and images (PNG and BMP), in both directions. On GNOME, the clipboard goes
  through the agent's GNOME Shell extension.
- **File clipboard:** files and folders in both directions, in the MS-RDPECLIP format. Host
  files are read on demand through a FUSE file system, so nothing is copied in advance.
- **Client cameras:** shown as PipeWire cameras of the user's session, with the client's
  controls (brightness, focus, zoom...); the agent decodes the H.264 stream in the guest with
  the system's OpenH264 library.
- **Client drives:** mounted with FUSE in `~/client-drives`; every file operation goes to the
  client as it happens.
- **Client printers:** CUPS queues with the client driver's options; jobs go to the client
  as OpenXPS, made with Ghostscript, with their PrintTicket.
- **File transfer:** files sent from the client are saved in Downloads.
- **Display effects:** wallpaper, font smoothing and animations can be turned off on request, on
  GNOME and Plasma, and are restored afterwards.

The release has an RPM for Fedora, which installs the agent with its systemd services, the udev
rule that starts the daemon when the agent port appears, and the CUPS backend; `make deploy`
installs the same from the sources.
