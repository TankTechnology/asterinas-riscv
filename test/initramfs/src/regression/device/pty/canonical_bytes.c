// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <poll.h>
#include <pty.h>
#include <termios.h>
#include <unistd.h>

#include "../../common/test.h"

FN_TEST(canonical_bytes)
{
	int master, slave;
	struct termios t;
	char buf[64];
	CHECK(openpty(&master, &slave, NULL, NULL, NULL));
	CHECK(tcgetattr(slave, &t));
	t.c_lflag = ICANON;
	t.c_iflag = IUTF8;
	t.c_cc[VERASE] = 0x7f;
	t.c_cc[VEOL] = _POSIX_VDISABLE;
	CHECK(tcsetattr(slave, TCSANOW, &t));

	// A single erase removes the entire second character. Disabled
	// special characters, tabs and unassigned controls remain data.
	const char input[] = "你好\x7f\t\0\x01" "end\n";
	const char expected[] = "你\t\0\x01" "end\n";
	struct pollfd pfd = { .fd = slave, .events = POLLIN };
	TEST_RES(write(master, input, sizeof(input) - 1),
		 _ret == sizeof(input) - 1);
	CHECK_WITH(poll(&pfd, 1, 2000), _ret == 1);
	TEST_RES(read(slave, buf, sizeof(buf)),
		 _ret == sizeof(expected) - 1 &&
			 !memcmp(buf, expected, sizeof(expected) - 1));

	t.c_iflag = ISTRIP;
	CHECK(tcsetattr(slave, TCSANOW, &t));
	TEST_RES(write(master, "\xc1\n", 2), _ret == 2);
	CHECK_WITH(poll(&pfd, 1, 2000), _ret == 1);
	TEST_RES(read(slave, buf, sizeof(buf)),
		 _ret == 2 && !memcmp(buf, "A\n", 2));
	CHECK(close(slave));
	CHECK(close(master));
}
END_TEST()

FN_TEST(input_cr_nl)
{
	int master, slave;
	struct termios t;
	char buf[16];
	CHECK(openpty(&master, &slave, NULL, NULL, NULL));
	CHECK(tcgetattr(slave, &t));
	t.c_lflag = ICANON;
	t.c_iflag = IGNCR | ICRNL;
	CHECK(tcsetattr(slave, TCSANOW, &t));

	// IGNCR takes precedence over ICRNL. A pasted CRLF ends one line.
	struct pollfd pfd = { .fd = slave, .events = POLLIN };
	TEST_RES(write(master, "a\rb\r\n", 5), _ret == 5);
	CHECK_WITH(poll(&pfd, 1, 2000), _ret == 1);
	TEST_RES(read(slave, buf, sizeof(buf)),
		 _ret == 3 && !memcmp(buf, "ab\n", 3));
	TEST_RES(poll(&pfd, 1, 0), _ret == 0);
	CHECK(close(slave));
	CHECK(close(master));

	// In noncanonical mode translate each input byte just once.
	CHECK(openpty(&master, &slave, NULL, NULL, NULL));
	CHECK(tcgetattr(slave, &t));
	t.c_lflag = 0;
	t.c_iflag = INLCR | ICRNL;
	t.c_cc[VMIN] = 2;
	t.c_cc[VTIME] = 0;
	CHECK(tcsetattr(slave, TCSANOW, &t));
	pfd.fd = slave;
	TEST_RES(write(master, "\n\r", 2), _ret == 2);
	CHECK_WITH(poll(&pfd, 1, 2000), _ret == 1);
	TEST_RES(read(slave, buf, sizeof(buf)),
		 _ret == 2 && !memcmp(buf, "\r\n", 2));
	CHECK(close(slave));
	CHECK(close(master));
}
END_TEST()
