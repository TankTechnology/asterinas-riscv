# SPDX-License-Identifier: MPL-2.0

"""Tests for the HTTP-Date clock correction.

The board has no RTC and its portal drops NTP, so the only reachable time
source is the `Date:` header of a plain HTTP response. The script must use it
without letting a broken or hostile server drag the clock out of range, and it
must skip the step when the clock is already close.
"""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


REPOSITORY_ROOT = Path(__file__).resolve().parents[3]
SCRIPT = REPOSITORY_ROOT / "tools/riscv/debian/rootfs/asterinas_clock_http.sh"

BUILD_TIME = "1704067200"  # 2024-01-01T00:00:00Z, the image's reproducible epoch
CURRENT = "1776109092"  # 2026-04-13T19:38:12Z, what the dummy RTC yields
HTTP_TIME = "1795247838"  # 2026-11-21T07:57:18Z, the real time
GATEWAY = "192.0.2.1"
GATEWAY_URL = f"http://{GATEWAY}/"
FALLBACK_URL = "http://114.114.114.114/"
DESKTOP_URL = "http://www.baidu.com/"


class MegrezClockHttpTests(unittest.TestCase):
    def _run(
        self,
        directory: Path,
        *,
        headers: dict[str, str | None],
        current: str = CURRENT,
        http_epoch: str = HTTP_TIME,
        build_time: str | None = BUILD_TIME,
        minimum_delta: str = "30",
    ) -> tuple[subprocess.CompletedProcess[str], Path, Path, Path]:
        build_file = directory / "asterinas-build-time"
        if build_time is not None:
            build_file.write_text(f"{build_time}\n", encoding="utf-8")
        cmdline = directory / "cmdline"
        cmdline.write_text(
            "console=ttyS0 loglevel=info init=/init "
            f"asterinas.net=eic7700-rj45,192.0.2.95/24,{GATEWAY}\n",
            encoding="utf-8",
        )
        last_time = directory / "last-time"
        date_log = directory / "date.log"
        curl_log = directory / "curl.log"
        table = directory / "headers.tsv"
        table.write_text(
            "".join(
                f"{url}\t{value}\n" for url, value in headers.items() if value
            ),
            encoding="utf-8",
        )

        fake_date = directory / "date"
        fake_date.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "+%s" ]; then\n'
            '    printf "%s\\n" "$CURRENT"\n'
            "    exit 0\n"
            "fi\n"
            'if [ "$1" = "--utc" ] && [ "$2" = "--date" ]; then\n'
            '    printf "%s\\n" "$HEADER_EPOCH"\n'
            "    exit 0\n"
            "fi\n"
            'if [ "$1" = "--utc" ] && [ "$2" = "--set" ]; then\n'
            '    printf "%s\\n" "$*" >>"$DATE_LOG"\n'
            "    exit 0\n"
            "fi\n"
            "exit 1\n",
            encoding="utf-8",
        )
        fake_date.chmod(0o755)

        fake_curl = directory / "curl"
        fake_curl.write_text(
            "#!/bin/sh\n"
            'for argument in "$@"; do url="$argument"; done\n'
            'printf "%s\\n" "$url" >>"$CURL_LOG"\n'
            "value=$(sed -n \"s|^$url[[:space:]]||p\" \"$CURL_TABLE\" | sed -n 1p)\n"
            'if [ -n "$value" ]; then\n'
            "    printf 'HTTP/1.1 200 OK\\r\\nDate: %s\\r\\n\\r\\n' \"$value\"\n"
            "else\n"
            "    printf 'HTTP/1.1 200 OK\\r\\n\\r\\n'\n"
            "fi\n",
            encoding="utf-8",
        )
        fake_curl.chmod(0o755)

        environment = os.environ.copy()
        environment.update(
            ASTERINAS_CMDLINE_FILE=str(cmdline),
            ASTERINAS_BUILD_TIME_FILE=str(build_file),
            ASTERINAS_LAST_TIME_FILE=str(last_time),
            ASTERINAS_DATE_COMMAND=str(fake_date),
            ASTERINAS_HTTP_COMMAND=str(fake_curl),
            ASTERINAS_CLOCK_HTTP_MINIMUM_DELTA=minimum_delta,
            ASTERINAS_CLOCK_HTTP_TIMEOUT="1",
            CURRENT=current,
            HEADER_EPOCH=http_epoch,
            DATE_LOG=str(date_log),
            CURL_LOG=str(curl_log),
            CURL_TABLE=str(table),
        )
        result = subprocess.run(
            ["/bin/sh", str(SCRIPT)],
            env=environment,
            check=False,
            capture_output=True,
            text=True,
            timeout=20,
        )
        return result, date_log, curl_log, last_time

    def test_stale_clock_is_set_from_the_date_header(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            result, date_log, curl_log, last_time = self._run(
                directory, headers={GATEWAY_URL: "Sat, 21 Nov 2026 07:57:18 GMT"}
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ASTERINAS_CLOCK_HTTP_APPLIED", result.stdout)
            self.assertIn(f"url={GATEWAY_URL}", result.stdout)
            self.assertIn(f"current_before={CURRENT}", result.stdout)
            self.assertEqual(
                date_log.read_text(encoding="utf-8").splitlines(),
                [f"--utc --set @{HTTP_TIME}"],
            )
            # The gateway comes from asterinas.net and is tried first: it is
            # the only source that works before the portal is authenticated.
            self.assertEqual(
                curl_log.read_text(encoding="utf-8").splitlines()[0], GATEWAY_URL
            )
            self.assertEqual(
                last_time.read_text(encoding="utf-8").strip(), HTTP_TIME
            )

    def test_close_clock_is_not_moved(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result, date_log, _, last_time = self._run(
                Path(temporary),
                headers={GATEWAY_URL: "Sat, 21 Nov 2026 07:57:18 GMT"},
                current=str(int(HTTP_TIME) + 5),
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ASTERINAS_CLOCK_HTTP_SKIPPED", result.stdout)
            self.assertFalse(date_log.exists())
            self.assertFalse(last_time.exists())

    def test_a_source_without_a_date_header_falls_through(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result, _, curl_log, _ = self._run(
                Path(temporary),
                headers={
                    GATEWAY_URL: None,
                    FALLBACK_URL: "Sat, 21 Nov 2026 07:57:18 GMT",
                },
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(
                f"ASTERINAS_CLOCK_HTTP_NO_DATE url={GATEWAY_URL}", result.stdout
            )
            self.assertIn("ASTERINAS_CLOCK_HTTP_APPLIED", result.stdout)
            self.assertIn(f"url={FALLBACK_URL}", result.stdout)
            self.assertEqual(
                curl_log.read_text(encoding="utf-8").splitlines(),
                [GATEWAY_URL, FALLBACK_URL],
            )

    def test_no_source_answers_without_failing_the_boot(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result, date_log, _, last_time = self._run(
                Path(temporary), headers={GATEWAY_URL: None, DESKTOP_URL: None}
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ASTERINAS_CLOCK_HTTP_FAILED", result.stdout)
            self.assertFalse(date_log.exists())
            self.assertFalse(last_time.exists())

    def test_a_date_before_the_image_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result, date_log, _, _ = self._run(
                Path(temporary),
                headers={GATEWAY_URL: "Thu, 01 Jan 1970 00:00:01 GMT"},
                http_epoch="1",
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ASTERINAS_CLOCK_HTTP_REJECTED", result.stdout)
            self.assertFalse(date_log.exists())

    def test_a_date_past_2100_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result, date_log, _, _ = self._run(
                Path(temporary),
                headers={GATEWAY_URL: "Sat, 01 Jan 2200 00:00:00 GMT"},
                http_epoch="7258118400",
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ASTERINAS_CLOCK_HTTP_REJECTED", result.stdout)
            self.assertFalse(date_log.exists())


if __name__ == "__main__":
    unittest.main()
