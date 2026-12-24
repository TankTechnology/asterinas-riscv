# Static HTML previews for an isolated shell

Start `python3 preview.py "$XDG_RUNTIME_DIR/preview.ticket"` in the unprivileged desktop session.
It opens the default browser once. Have the launcher copy only the private ticket
to `/work/home/.preview.json` in the corresponding DSH environment, with mode 0600.
Both processes need to share the loopback interface.
The ticket grants permission to replace the current snapshot.
Never pass the X11 cookie, session bus, browser profile, or an API key.

Run `node publish.cjs "架构 图.html" theme.css` from the project directory
after each complete save. List all local assets explicitly, using paths
relative to this directory. A snapshot can contain up to 64 files in
HTML, CSS, PNG, JPEG, and WebP formats, under 3 MiB in total.
The returned receipt confirms that the service accepted the snapshot.
Check the tab title and visible content to confirm it rendered.
The viewer loads documents in a sandboxed frame with scripting disabled.

Stop the preview server with Ctrl+C and remove the private ticket from DSH.
Run `python3 -B -m unittest` in this directory for the loopback tests.

## Offline browser test

Run `python3 -B check_firefox.py` as an ordinary user from this directory
in the full checkout with Firefox, Python Pillow, and Node installed.
The test creates a temporary profile and a private loopback preview server.
It checks five revisions with relative CSS and a PNG, verifies their pixel
colors, checks that a separate tab survives, and rejects an out-of-tree path
and a symbolic link. It exercises the local publisher without invoking DSH
or contacting a model provider.
