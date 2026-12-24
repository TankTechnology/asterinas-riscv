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
