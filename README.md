# ameleo-display-agent-linux

A Linux guest agent for QEMU `-display dbus`, written in Rust. It replaces spice-vdagent: the
host and the agent talk over one virtio-serial port, with a peer-to-peer D-Bus session on it
and one versioned D-Bus interface per feature, as defined by
[ameleo-display-protocol](https://github.com/ameleo/ameleo-display-protocol). The Windows
agent is [ameleo-display-agent-win](https://github.com/ameleo/ameleo-display-agent-win).

It provides the absolute mouse, the clipboard (text, images and files), the file transfer to
Downloads, the client cameras, drives and printers, the display effects, and the signed-in user's
consent before someone views or controls the session.

## QEMU setup

```
-device virtio-serial-pci,id=virtserial1
-chardev dbus,id=agent0,name=fr.ameleo.agent.0
-device virtserialport,name=fr.ameleo.agent.0,chardev=agent0,bus=virtserial1.0,nr=1
```

The guest sees the port as `/dev/virtio-ports/fr.ameleo.agent.0`. The agent does not use the
`qemu-vdagent` chardev or the `com.redhat.spice.0` port.

The agent works in Wayland sessions of GNOME (45 or later), Plasma 6 and the wlroots
compositors. It does not support X11 sessions.

## Repository layout

The agent is one program, `ameleo-display-agent`, with two roles, as spice-vdagentd and
spice-vdagent have:

| Role | Role in the guest |
|---|---|
| `ameleo-display-agent daemon` | The system service, run as root: the port, the host's D-Bus session, the pointer and the session lock |
| `ameleo-display-agent session` | The session agent, run as the user in each graphical session: the clipboard, the monitor layout, the client cameras and drives, files sent by the host and the desktop effects |

The modules of `src`, by feature:

| Module | Role |
|---|---|
| `main`, `ipc` | The entry point, and the private D-Bus interfaces between the daemon and the session agents |
| `channel/` | The virtio-serial port and the D-Bus sessions on it |
| `daemon/` | The host's interfaces, the uinput pointer, logind and the session agents |
| `session/` | The clipboard (Wayland or GNOME Shell), the file clipboard, the client cameras (PipeWire), the client drives (FUSE), the monitors, file transfer, desktop effects and the user's consent (notifications, border) |
| `cups_backend` | The `ameleo` CUPS backend, which hands the client printers' jobs to the daemon |

`gnome-shell-extension/` holds the GNOME Shell extension that gives the clipboard to the agent
on GNOME and draws the consent border there, and `packaging/` the systemd units, the udev rule and the CUPS backend.

## Building

With stable Rust, PipeWire's development files and libclang (Fedora: `pipewire-devel` and
`clang`; Debian and Ubuntu: `libpipewire-0.3-dev` and `clang`):

```
make
```

At run time, the client cameras need PipeWire and the Cisco OpenH264 library (Fedora: the
`openh264` package, from the `fedora-cisco-openh264` repository that Fedora enables by default),
version 2.6 or later. Without it, the agent works, but `AddCamera` fails. The file clipboard and
the client drives need FUSE 3 (`/dev/fuse` and `fusermount3`, from the `fuse3` package). The
client printers need CUPS and Ghostscript.

## Installing in the guest

On Fedora, install the RPM of the
[releases page](https://github.com/ameleo/ameleo-display-agent-linux/releases):

```
sudo dnf install ./ameleo-display-agent-0.1.0-1.fc44.x86_64.rpm
```

It brings CUPS, Ghostscript and FUSE with it; the client cameras also need `openh264`, from
the `fedora-cisco-openh264` repository. The package enables the session agent for the
graphical sessions of every user and starts the daemon if the agent port is there.
`make rpm` builds the RPM and the source RPM from the Git tree, in `target/rpm`.

From the sources, build as yourself, then install as root:

```
make
sudo make deploy
```

`deploy` installs the agent under `/usr` (set `PREFIX` to change it), reloads systemd and udev,
and enables the session agent for the graphical sessions of every user. Run it again after each
change: it installs the new binary and restarts the daemon if it is running. `sudo make
uninstall` removes everything.

udev starts the daemon, `ameleo-display-agent.service`, when the agent port appears, at boot
too, and systemd stops it when the port goes away; the service needs no `enable`. Each graphical
session starts its session agent, `ameleo-display-agent-session.service`, a systemd user
service. To restart your own session agent on a new binary, without root, run
`make restart-session`.

On GNOME, each user must also enable the extension, then log out and in again:

```
gnome-extensions enable ameleo-display-agent@ameleo.fr
```

To enable it for all users, add it to the `enabled-extensions` key in a dconf default.

If spice-vdagent is installed, stop and disable it (`spice-vdagentd.service` and the
`spice-vdagent` autostart entry): both agents would drive the pointer and the clipboard.

### Debugging

Both roles write their logs to the journal:

```
journalctl -u ameleo-display-agent
journalctl --user -u ameleo-display-agent-session
```

To run the daemon in the foreground, stop the service first, because only one process can open
the port:

```
sudo systemctl stop ameleo-display-agent
sudo AMELEO_DISPLAY_AGENT_LOG=debug ameleo-display-agent daemon
```

| Variable | Default | Effect |
|---|---|---|
| `AMELEO_DISPLAY_AGENT_LOG` | `info` | The `tracing` filter, such as `debug` or `debug,ameleo_display_agent::daemon::host=trace` (to see pointer events) |
| `AMELEO_DISPLAY_AGENT_CAMERA_DUMP` | unset | A directory where the session agent saves each client camera's H.264 stream as it comes (`camera-<id>.h264`), to look into a camera problem |
| `AMELEO_DISPLAY_AGENT_DRIVES` | `~/client-drives` | The folder where the session agent mounts the client drives |
| `AMELEO_DISPLAY_AGENT_SOCKET` | `/run/ameleo-display-agent/session.sock` | The socket between the daemon and the session agents, for development |

To set them for the services, use `systemctl edit` and add `Environment=` lines under
`[Service]`.

`cargo test` runs the unit tests, and a test that goes from a host client, through the D-Bus
framing, to the daemon and to a session agent. In a Wayland session with wl-clipboard,
`cargo build && cargo test -- --ignored` also runs the real session agent on the desktop's
clipboard, in both directions. That test changes the clipboard.

## How the agent implements the protocol

[ameleo-display-protocol](https://github.com/ameleo/ameleo-display-protocol) documents the D-Bus
interfaces for hosts. This section describes how this agent implements them in Linux.

### Daemon and session agents

* **Daemon.** The daemon runs as root. It owns the port, serves the host's D-Bus session on it,
  and follows the seat0 session through logind: which user is in front of the screen, and
  whether the session is locked. On `Agent1.Reset`, it locks that session.
* **Session agents.** Each graphical session runs a session agent as its user. It connects to
  the daemon on `/run/ameleo-display-agent/session.sock`, with a peer-to-peer D-Bus connection:
  the daemon serves `fr.ameleo.DisplayAgent.Daemon1` and `fr.ameleo.DisplayAgent.HostDrive1`,
  and the session agent serves `fr.ameleo.DisplayAgent.Session1`, `fr.ameleo.DisplayAgent.Camera1`
  and `fr.ameleo.DisplayAgent.Drive1` (see `src/ipc.rs`).
* **One user.** The daemon knows the user of each session agent from the socket. Only the agent
  of the user in front of the screen gets the host's requests; the agents of other users get
  nothing.

### Port

The Linux virtio console driver reports the host's side of the port: while the host is away,
reads return the end of the file and `poll` returns `POLLHUP`. The daemon takes the first end of
the file after data as a disconnection, and starts its D-Bus framing again, so that a message
cut in the middle cannot swallow the next handshake. As the Windows agent does, it also follows
the D-Bus framing to see a new handshake, whatever the port reports.

### Pointer

* **Device.** The daemon creates a uinput absolute mouse, as QEMU's USB tablet is: absolute
  axes, five buttons and both wheels, with high resolution scrolling. The compositor maps it to
  the bounding box of all monitors, in logical coordinates.
* **Monitors.** The session agent reads the layout from `wl_output` and `xdg_output`. The
  connector `Virtual-N` is the virtio-gpu scanout `N-1`, the `head` of the protocol. The host
  gives pixels of the head's mode, and the daemon scales them to the logical size, so HiDPI and
  fractional scaling work.
* **Login screen.** Without a session agent, the daemon reads the heads from DRM and places them
  side by side at scale 1, as the compositors do by default.

### Clipboard

* **Plasma and wlroots.** The session agent uses `ext-data-control-v1`, or
  `wlr-data-control-unstable-v1`, which works without a window. It fetches host data only when a
  guest app pastes it.
* **GNOME.** Mutter has no data control protocol, so the clipboard goes through the agent's
  GNOME Shell extension. The extension only answers `/usr/bin/ameleo-display-agent` (or
  `/usr/local/bin`), so that other apps cannot use it to get around the clipboard rules of
  Wayland. The Shell needs the data when the selection is set: when the host copies, the agent
  fetches the data at once, in one format (text if there is any, PNG otherwise).
* **Formats.** Text is UTF-8 with `\n` line endings on both sides. The agent converts images
  between PNG and BMP when one side has only one of them, and exports JPEG copies as PNG.
* **Lock.** The agent does not give out the guest clipboard while the session is locked.

### File clipboard

Files and folders go through the clipboard in both directions, in the MS-RDPECLIP format, so a
host that bridges an RDP client passes them on as they are.

* **Guest to host.** When the user copies files in a file manager (`text/uri-list` or
  `x-special/gnome-copied-files`), the agent offers a file list to the host. It walks the copied
  files and folders as the user, and reads each file only when the host asks for it
  (`FileContents`). It follows a link to a file, but not a link to a folder below the copied
  items, and leaves out pipes and devices.
* **Host to guest.** Linux file managers paste paths, not file contents. So that nothing is
  copied into the guest in advance, the agent mounts a read-only FUSE file system on
  `$XDG_RUNTIME_DIR/ameleo-display-agent/clipboard`, which only the user can see. When the user
  pastes, the agent locks the host's clipboard content (`LockClipData`), puts the host's list in
  a folder of that file system, and gives the paths to the file manager. The file manager's
  reads go to the host as `FileContents` requests while it copies, with its own progress dialog.
  The last four host lists stay readable, so that a long copy survives a few new host copies.
* **Names.** The agent checks the names that come from the host: no `..`, no root and no `/`.
* **Lock.** The host cannot read the guest files while the session is locked.

Without FUSE (`/dev/fuse` and `fusermount3`), host files cannot be pasted; the rest works.

### Cameras

Each client camera becomes a PipeWire camera of the user's session, named after the client
camera: a node of class `Video/Source` and role `Camera`. The apps that use cameras through
PipeWire or the camera portal list it, such as Firefox, Chromium, OBS and GNOME Snapshot.

* **Formats.** The node offers the formats of `AddCamera` as raw I420 video. When an app starts
  the camera, the agent sends `StreamRequested` with the format the app chose; when the last app
  stops it, `StreamStopped`. Apps often pause and start again while they settle on a format: a
  stop is told to the host only after half a second.
* **Decoding.** The agent decodes the H.264 stream in the guest with the system's Cisco OpenH264
  library, loaded at run time, so that no codec is built into the agent. Each picture drives the
  node at the client's frame rate: the node moves the graph's clock on and stamps the picture
  with its time, because apps such as GNOME Snapshot show pictures by that clock. While an app
  has not taken the last picture, a newer one replaces it instead of piling up. When the decoder lost track (a stream that does not start on
  an IDR, or a frame dropped because the decoder is behind), the agent sends `KeyFrameNeeded`,
  at most once a second.
* **The decoder's sandbox.** The stream comes from the client as it is, so the decoder does not
  run in the session agent. Each camera has its own decoder process,
  `ameleo-display-agent camera-decoder`, which loads OpenH264 and then locks itself down
  before it reads any frame. It cannot reach any file or the network (Landlock), it may only
  make the system calls of memory, of its pipes and of time (seccomp), it cannot gain
  privileges, and it is limited to 1 GiB of memory and no new process. It dies with the agent.
  The agent checks the size of each picture before reading it, and kills a decoder that breaks
  the protocol or takes more than 2 seconds for a frame. The next frame starts a new decoder,
  from the next key frame.
* **Sessions.** The cameras are in the session of the user in front of the screen. When another
  user's session becomes active, they move to it, and the host is told that they stopped.
* **Apps that use V4L2 directly.** Apps that open `/dev/video*` themselves do not see PipeWire
  cameras. PipeWire's `pw-v4l2` wrapper gives them the PipeWire cameras:
  `pw-v4l2 <app>`.
* **Controls.** The client's controls (`SetControls`) become properties of the node, as
  PipeWire's own V4L2 cameras have them: brightness, contrast, hue, exposure, white balance,
  focus, pan, tilt, zoom..., each with an automatic mode switch when the client has one. Apps that
  set camera properties through PipeWire, such as OBS, show them, and `pw-v4l2` gives them to
  V4L2 apps. When an app changes one, the agent sends `ControlRequested`; the node shows the new
  value when the host answers with `ControlValue`.

### Drives

Each client drive becomes a folder of `~/client-drives`, named after the drive's label (`C on
PC-CLIENT`); `AddDrive` returns its path. GNOME Files shows it in its sidebar, as it does for
mounts in the home folder. On Plasma, the agent adds it to the Places of Dolphin and the file
dialogs (`~/.local/share/user-places.xbel`) and removes it with the drive: Dolphin's Devices
list only disks and a few network file systems.

* **FUSE.** The session agent mounts each drive as a FUSE file system of the user, which other
  users cannot see. Every operation of a guest app becomes one call of `Host.Drive1`, through
  the daemon: nothing of the client's files is copied into the guest. The open goes to the
  client with sharing for everyone, since Linux apps do not ask for sharing modes, so the
  client's file system decides on existing files and folders.
* **Attributes.** A file the client marks read-only shows without write permission, and
  `chmod` sets or clears that attribute. Files and folders belong to the user.
* **Caches.** RDPDR gives one directory entry per round trip, so the agent trusts what the
  client said of a file or a folder for 5 seconds. The client's changes (`Changed`) and the
  user's own changes through the drive drop what the agent knew at once.
* **Sessions.** The drives are mounted in the session of the user in front of the screen. When
  another user's session becomes active, they move to it.
* **End.** `RemoveDrive`, `Agent1.Reset` and stopping the session agent unmount the drives, even
  while an app still uses them: the app then gets errors. A session agent that was killed
  leaves its mounts behind; the next one unmounts them.

Without FUSE, `AddDrive` fails; the rest works.

### Printers

Each client printer becomes a CUPS queue named after it (`HP_LaserJet_redirection_2`, with the
client's name as its description), so every print dialog lists it.

* **Options.** The queue's PPD is made from the client driver's PrintCapabilities: paper sizes,
  two-sided printing, color, trays, media types and the driver's own features, with the
  display names the driver gives and the defaults of its default PrintTicket. The standard
  ones use CUPS's names (`PageSize`, `Duplex`, `ColorModel`, `InputSlot`...), so the dialogs
  show them in their usual places. CUPS itself makes the copies, n-up and page ranges. The
  margins are the driver's (`psk:PageImageableSize`), at least 4.2 mm: many Linux apps lay the
  document out from the printer's margins, and a PDF printer has none.
* **Jobs.** CUPS gives each job as PDF to the agent's `ameleo` backend, which it runs as `lp`.
  The backend makes an XPS document of it with Ghostscript, in two passes since `xpswrite`
  cannot write fonts: the text first becomes vector outlines (`pdfwrite` with `NoOutputFonts`),
  then `xpswrite` makes the document. The backend hands it to the daemon over
  `/run/ameleo-display-agent/print.sock`, which only root and `lp` may use. The daemon moves the
  document to OpenXPS, the format Windows makes and the host expects, and writes the job's
  PrintTicket into it (`Metadata/Job_PT.xml`): the client's default ticket, with the options
  chosen in the dialog put in. The driver's other settings, its `PageDevmodeSnapshot` among
  them, stay as they are. The document goes to the host in 256 KiB chunks (`BeginJob`,
  `WriteJob`, `EndJob`).
* **One user.** Only the user in front of the screen may print to the queues
  (`lpadmin -u allow:`); they follow that user. The client's default printer becomes that
  user's default (`lpoptions -d`).
* **Sessions.** When the host session ends, no one may print for 60 seconds: a printer
  of the same name in the next session takes its queue over, and the others are deleted.
  `RemovePrinter` deletes the queue at once, and the daemon deletes queues that a previous
  daemon left when it starts.
* **Preferences.** The client driver's own dialog (`DocumentProperties`) cannot be opened:
  Linux print dialogs have no place for it. Its options are in the dialogs' advanced settings.

### File transfer

* Files are saved in the user's Downloads folder (`XDG_DOWNLOAD_DIR`), as the user. When the
  name is taken, the agent adds ` (n)` to it.
* The agent checks the free space first, and refuses names with `/`, control characters, `.` or
  `..`. It removes the file of a transfer that does not finish.
* When the file is complete, the file manager shows it (`org.freedesktop.FileManager1`).
* Transfers are refused while the session is locked.

### Desktop effects

The daemon keeps the host's choice in `/var/lib/ameleo-display-agent/effects`, and each session
agent applies it when it starts, so it holds across reboots and is applied again at each logon.
Before it turns an effect off, the agent saves the user's own setting in
`~/.local/state/ameleo-display-agent/effects-saved`; turning the effect back on restores that
setting.

| Effect | GNOME (`gsettings`) | Plasma |
|---|---|---|
| Wallpaper | `org.gnome.desktop.background picture-options 'none'` | The `org.kde.color` wallpaper plugin, through a Plasma script |
| Font smoothing | `org.gnome.desktop.interface font-antialiasing 'none'` | `XftAntialias=false` in `kdeglobals` |
| Animations | `org.gnome.desktop.interface enable-animations false` | `AnimationDurationFactor=0` in `kdeglobals` |

### Consent

Before someone else watches the session or takes control of it (shadowing, remote assistance),
the host asks the user in front of the screen (`fr.ameleo.Agent.Consent1`). The daemon decides;
the session agent of that user only shows the request and tells the answer.

* **The request.** A critical notification of the desktop with Refuse and Accept, which stays
  until it is answered. Anything but Accept refuses it: closing it, clicking its text, or 30
  seconds without an answer. Accept does nothing for a second after the request appears, so
  that a click meant for something else does not answer it: the request then shows again.
* **Refused at once.** A request is refused without being shown while the session is locked,
  the login screen shows, no session agent runs for the user, or another request is shown.
* **While it lasts.** A resident notification says who sees or controls the session, with Stop
  (and Take control back under control); closed, it comes back. A border runs around every
  screen: orange under control, blue when the screen is only seen. On Plasma and the wlroots
  compositors it is drawn with the layer shell; on GNOME, by the Shell extension.
* **When it stops.** Every consent stops, and the host hears it, when the session locks, the
  user in front of the screen changes, or the client goes away (`Agent1.Reset`). A new D-Bus
  session drops them without a call, as the host does.

## Comparison with spice-vdagent

| spice-vdagent | This agent |
|---|---|
| Absolute mouse through uinput, multiple monitors | Same, with the layout of the Wayland compositors, HiDPI and fractional scaling, plus the horizontal wheel and high resolution scrolling |
| Clipboard text and images, on X11 and partly on Wayland | Text, PNG and BMP on Wayland: GNOME, Plasma and wlroots |
| Clipboard file lists through spice-webdavd | Replaced by the MS-RDPECLIP file clipboard, both ways, without webdavd: host files are read on demand through FUSE |
| Folder sharing through spice-webdavd | Replaced by the client drives (MS-RDPEFS), mounted with FUSE |
| File transfer to Downloads, `name (n).ext` | Same, with flow control through method replies; refused while the session is locked |
| Reset when the client disconnects | `Agent1.Reset()`, which also locks the session, done implicitly on every new session |
| Monitor configuration | **Left out on purpose**: the layout belongs to the display driver and the compositor |
| Capability bitmask | Replaced by D-Bus interfaces and introspection |

## Not supported yet

* X11 sessions, and the clipboard on the login screen.
* Packages for other distributions than Fedora (deb).

## License

The agent is free software under the GNU General Public License, version 3 only; see
[LICENSE](LICENSE). The D-Bus interfaces it implements,
[ameleo-display-protocol](https://github.com/ameleo/ameleo-display-protocol), are under the MIT
or Apache-2.0 license, so that other hosts and agents can implement them.
