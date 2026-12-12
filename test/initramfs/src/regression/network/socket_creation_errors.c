// SPDX-License-Identifier: MPL-2.0

#include <assert.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <sys/socket.h>
#include <unistd.h>

int main(void)
{
	const struct {
		int pair, family, type, protocol, error;
	} cases[] = {
		{ 0, AF_UNIX, SOCK_STREAM, IPPROTO_TCP, EPROTONOSUPPORT },
		{ 1, AF_UNIX, SOCK_STREAM, IPPROTO_TCP, EPROTONOSUPPORT },
		{ 0, AF_INET, SOCK_STREAM, IPPROTO_UDP, EPROTONOSUPPORT },
		{ 0, AF_INET, SOCK_DGRAM, IPPROTO_TCP, EPROTONOSUPPORT },
		{ 0, AF_INET, SOCK_RAW, 0, EPROTONOSUPPORT },
		{ 1, AF_UNSPEC, SOCK_STREAM, 0, EAFNOSUPPORT },
		{ 1, AF_INET, SOCK_STREAM, IPPROTO_TCP, EOPNOTSUPP },
		{ 0, AF_UNIX, SOCK_STREAM | (1 << 26), 0, EINVAL },
		{ 1, AF_UNIX, SOCK_STREAM | (1 << 26), 0, EINVAL },
	};
	int passed = 0;
	for (unsigned int i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
		int pair[2] = { -1, -1 };
		errno = 0;
		int ret = cases[i].pair ?
				  socketpair(cases[i].family, cases[i].type,
					     cases[i].protocol, pair) :
				  socket(cases[i].family, cases[i].type,
					 cases[i].protocol);
		int valid = ret == -1 && errno == cases[i].error;
		printf("SOCKET_CREATION_CASE case=%u ret=%d errno=%d expected=%d passed=%d\n",
		       i, ret, errno, cases[i].error, valid);
		passed += valid;
		if (ret >= 0) {
			if (cases[i].pair) {
				close(pair[0]);
				close(pair[1]);
			} else
				close(ret);
		}
	}
	int pair[2];
	assert(!socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
	char byte;
	assert(write(pair[0], "x", 1) == 1);
	assert(read(pair[1], &byte, 1) == 1 && byte == 'x');
	assert(!close(pair[0]) && !close(pair[1]));
	passed++;
	printf("SOCKET_CREATION_%s cases=%d/10\n",
	       passed == 10 ? "PASS" : "FAIL", passed);
	return passed != 10;
}
