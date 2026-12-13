// SPDX-License-Identifier: MPL-2.0

// QEMU-only bounded I/O/PSI probe. Do not add this to native daily gates.
// Use --qemu-only with /var/tmp on a disposable guest disk.
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define WORKERS 2
#define BLOCK 65536
#define BLOCKS 64
#define ROUNDS 2

static unsigned long long stall_total(void)
{
	FILE *file = fopen("/proc/pressure/io", "r");
	assert(file);
	char line[256];
	assert(fgets(line, sizeof(line), file));
	char *field = strstr(line, "total=");
	unsigned long long total;
	assert(field && sscanf(field, "total=%llu", &total) == 1);
	assert(!fclose(file));
	return total;
}

static void worker(int fd, int index, int ready)
{
	unsigned char bytes[BLOCK];
	char start;
	assert(read(ready, &start, 1) == 1 && start == 'R');
	assert(!close(ready));
	for (int round = 0; round < ROUNDS; round++) {
		for (int block = 0; block < BLOCKS; block++) {
			for (size_t i = 0; i < sizeof(bytes); i++)
				bytes[i] = (i + block + round + index * 17) % 251;
			assert(pwrite(fd, bytes, sizeof(bytes), block * (off_t)BLOCK) == sizeof(bytes));
		}
		assert(!fdatasync(fd));
		for (int block = 0; block < BLOCKS; block++) {
			assert(pread(fd, bytes, sizeof(bytes), block * (off_t)BLOCK) == sizeof(bytes));
			for (size_t i = 0; i < sizeof(bytes); i++)
				assert(bytes[i] == (i + block + round + index * 17) % 251);
		}
	}
	assert(!close(fd));
	_exit(0);
}

int main(int argc, char **argv)
{
	assert(argc == 2 && !strcmp(argv[1], "--qemu-only"));
	alarm(40);
	char directory[] = "/var/tmp/ltp-qemu-io-XXXXXX";
	assert(mkdtemp(directory));
	char paths[WORKERS][128];
	int files[WORKERS], ready[2];
	pid_t children[WORKERS];
	for (int i = 0; i < WORKERS; i++) {
		assert(snprintf(paths[i], sizeof(paths[i]), "%s/file-%d", directory, i) > 0);
		files[i] = open(paths[i], O_CREAT | O_EXCL | O_RDWR, 0600);
		assert(files[i] >= 0);
	}
	assert(!pipe(ready));
	unsigned long long before = stall_total();
	for (int i = 0; i < WORKERS; i++) {
		children[i] = fork();
		assert(children[i] >= 0);
		if (!children[i]) {
			assert(!close(ready[1]));
			for (int j = 0; j < WORKERS; j++) if (j != i) assert(!close(files[j]));
			worker(files[i], i, ready[0]);
		}
	}
	assert(!close(ready[0]));
	assert(write(ready[1], "RR", WORKERS) == WORKERS);
	assert(!close(ready[1]));
	for (int i = 0; i < WORKERS; i++) {
		int status;
		assert(waitpid(children[i], &status, 0) == children[i]);
		assert(WIFEXITED(status) && !WEXITSTATUS(status));
		assert(!close(files[i]) && !unlink(paths[i]));
	}
	assert(!rmdir(directory));
	unsigned long long after = stall_total();
	assert(after >= before);
	printf("QEMU_IO_DATA_PASS workers=%d bytes_per_worker=%d rounds=%d\n",
	       WORKERS, BLOCK * BLOCKS, ROUNDS);
	printf("QEMU_IO_PSI before_us=%llu after_us=%llu delta_us=%llu observed=%d\n",
	       before, after, after - before, after > before);
	if (after == before) return 2; /* Data passed; PSI coverage is unproven. */
	puts("QEMU_IO_PRESSURE_PASS");
	return 0;
}
