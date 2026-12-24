# Megrez desktop acceptance probes

Use a verified idle X11 desktop on a recoverable trial with the regular user
(UID 1000), the session D-Bus address and the desktop environment.
Run one probe at a time. Keep the serial observer and SSH health checks
outside these user programs. Preserve stdout, stderr and the exit status.
Run Python with assertions enabled. A timeout, a different foreground application
or a missing result marker is a failed check. Stop and inspect the session
before attempting to close any window left by a failed check.

## Download, cancel and restart

Use the image's Firefox ESR and
`/run/asterinas-tools/browser_m5_marionette_gate.py`.
Record the default browser's PID, window handles, active tab and download
preferences before the run. Keep the same WebDriver session for handle
comparison. Repeat these checks, including an SSH
reconnect. Keep personal URLs and preferences out of the logs.

```sh
timeout 325 python3 -IB tools/riscv/apps/guest/check_downloads.py
```

The probe starts a separate, offline Firefox with temporary home, profile
and download directories. The fixture server binds to IPv4 loopback only.
A temporary extension in this profile reports Firefox download records
and can cancel only the active, throttled test URL. The page triggers the
downloads with real link clicks. It uses a 64 KiB file, an 8 MiB file and
an 8 MiB response sent in 32 KiB chunks at 350 ms intervals. Cancellation
requires partial data on disk, an interrupted browser record, an incomplete
server transfer and no leftover target or partial file.
A retry must use a new ID and send the entire response without a Range header.
No resume support is inferred.

For each completed transfer, compare the server byte count and browser
file size to the target length and verify the entire file by SHA-256.
The controlled transfers leave a gap before the last byte to check the
browser's sampled progress count too. For a separate unpaced 8 MiB
transfer, record the difference between sampled progress and final size.
Only accept `FIREFOX_DOWNLOAD_PASS` after a normal browser exit.

## Inspect PCManFM selection during a view change

Use a verified RISC-V build of Debian libfm 1.4.0-2 with GTK 3.
Apply [the icon layout patch](../../debian/rootfs/libfm-defer-icon-scroll.patch)
and then [the selection patch](../../debian/rootfs/libfm-selection-cache.patch)
with `patch -p1 --fuzz=0` from the extracted source directory.
The second patch invalidates both cached selection lists immediately.
The 200 ms limit on view notifications remains in place.
Build in an isolated environment, compare the SONAME and exported symbols
with the board library and extract the candidate into a private directory.
Keep the desktop library and boot image unchanged.

Build the observer with GTK 3 and libfm GTK 3 development headers.
The following example assumes a native RISC-V build environment.
For a cross build, use the target compiler and corresponding headers.
The module resolves the GTK and libfm symbols inside PCManFM.

```sh
cc -O2 -Wall -Werror -shared -fPIC -Wl,-z,relro,-z,now \
    $(pkg-config --cflags gtk+-3.0) -I/usr/include/libfm-1.0 \
    selection.c -o selection.so
```

On the idle desktop, ensure that only the desktop PCManFM is running.
Use a private directory for the module and library. Run as UID 1000
with Python Xlib, xdotool, wmctrl and dbus-run-session available.
The script checks the hash of the mapped library for the recorded builds.
For a rebuild, review and pin the new digest before running the test.

```sh
timeout 250 python3 -IB check_selection.py /path/to/selection.so /path/to/libfm-gtk3.so.4
```

Omit the library argument to test the installed build.
Only the child PCManFM loads the observer and optional library.
Each run creates a temporary HOME, XDG directories, a D-Bus session
and a tree with a unique name. The probe removes one empty directory,
then checks the window, PID, focus, selection and cached path before Return.
It verifies the destination by reading its unique marker.
Inspect the timestamped events and require four fast runs and four runs
with a 650 ms pause, alternating between icon and list views.
Accept only normal exits with the original desktop PID intact and
`PCMANFM_SELECTION_PASS`. Stop on an unexpected dialog.

In the fast group the probe sends Home immediately after sampling the view.
If the model still lists all 25 items, it records the pending notification
and stops before Return until the view reports 24 items. It sends no extra
navigation keys. A stale selection or cache at that point fails the run.
For the list view the observer reads GTK's selected row.
For the icon view the `source` field indicates whether GTK exposes the
accessibility selection or the probe uses the libfm path with the widget's
selection count. In both cases the destination and marker must match.

## Open a local file through GIO

Run `check-desktop.sh` first. Require the system associations, the temporary
override and writable per-user directories. Check that the viewers and
archive manager are closed and only the original PCManFM desktop is running.
Allow each viewer to close before starting the next case.
Compile `folder_item.c` into `folder_item.so` with the same command and
headers as for `selection.c`. Verify its hash before use.

```sh
for sample in png png-mixed pdf zip
do
    timeout 116 python3 -IB check_associations.py "$sample" || exit 1
done
timeout 116 python3 -IB check_associations.py folder /path/to/folder_item.so
```

Each case creates its own tmpfs directory. Check the reported MIME type,
default application, visible window, process identity, verified content,
window closure and `GIO_CONTENT_OK`. The image and PDF tests check the
geometry of a four-color pattern in memory. No screenshots are saved.
The mixed directory includes a PDF, ZIP and folder alongside the PNG.
An optional Ristretto warning about an unavailable thumbnail service
is closed only when its parent, process, foreground window and accessible
label match. The probe leaves the warning preference unchanged.
Such a warning means this run does not verify thumbnail generation.

The ZIP test finds a unique member through the accessibility API.
GIO resolves the folder association in the real session, then launches
a separate PCManFM with private runtime and configuration directories.
The observer exposes the single visible model item as an X11 property
on this test window. The script compares its absolute path with the
fixture, closes the window and rechecks the desktop PID.
These tests use GIO and do not simulate a mouse double-click.

## Add LibreOffice to an expanded Megrez desktop

Use a Debian installation with room for the additional packages
and writable space for the user's documents.
The base browser image keeps its original package set and size.
Run the package step as root with a current trusted APT index,
then run the desktop step as the regular user in the graphical session.

```sh
sudo bash tools/riscv/apps/guest/setup-office.sh
bash tools/riscv/apps/guest/setup-office.sh
python3 -IB tools/riscv/apps/guest/check_office.py
```

The desktop step adds a Chinese launch shortcut if the desktop directory exists.
For a new LibreOffice profile, it selects the Chinese interface
and skips the first-run dialog and daily tips.
It fills missing or generic Office associations while preserving
entries in the user's MIME preferences.
PDF and HTML retain their own viewers.

The probe creates a private temporary LibreOffice profile.
It saves a Chinese paragraph, a spreadsheet with a formula,
three presentation slides, a rectangle and a MathML expression.
It checks the saved XML and reopens the files to produce PDFs.
Expect five successful exports and page counts of 1, 1, 3, 1 and 1.
A zero process exit alone cannot confirm a conversion.
Check file manager activation, input focus, clipboard and slideshow
playback separately in a disposable graphical session.

## Document portal

On a system with FUSE, the desktop portal, its permission store,
PyGObject, and D-Bus, run the following command as an ordinary user.

```sh
bash tools/riscv/apps/guest/check_document_portal.sh
```

The test runs two private D-Bus sessions using one temporary home.
It adds a file, checks the per-application FUSE views, revokes access,
grants access again, restarts the service, and deletes the document ID.
It checks visibility through the portal. It does not establish that a sandboxed
application cannot open the original host path by other means.
Keep the log and inspect the temporary mount on failure.
