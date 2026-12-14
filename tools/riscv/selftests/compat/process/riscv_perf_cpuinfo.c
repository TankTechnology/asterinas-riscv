// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef SYS_riscv_hwprobe
#define SYS_riscv_hwprobe 258
#endif

/* perf record reads all three IDs while writing its perf.data header. */
int main(void)
{
	struct {
		int64_t key;
		uint64_t value;
	} pairs[] = { { 0, 0 }, { 1, 0 }, { 2, 0 } };
	assert(syscall(SYS_riscv_hwprobe, pairs, 3, 0, NULL, 0) == 0);
	FILE *file = fopen("/proc/cpuinfo", "r");
	assert(file);
	const char *names[] = { "mvendorid", "marchid", "mimpid" };
	unsigned int mask = 0, cpus = 0;
	char line[512], key[32], isa[256];
	unsigned long value;
	while (fgets(line, sizeof(line), file)) {
		if (sscanf(line, "processor : %lu", &value) == 1) {
			assert(!cpus || mask == 31);
			cpus++;
			mask = 0;
		} else if (sscanf(line, "hart : %lu", &value) == 1) {
			mask |= 8;
		} else if (sscanf(line, "isa : rv64%255[a-z]", isa) == 1) {
			unsigned long caps = 0;
			for (char *p = isa; *p; p++)
				caps |= 1UL << (*p - 'a');
			assert(caps == getauxval(AT_HWCAP));
			mask |= 16;
		} else if (sscanf(line, "%31s : %lx", key, &value) == 2) {
			for (int i = 0; i < 3; i++) {
				if (strcmp(key, names[i]))
					continue;
				assert(pairs[i].key == i && pairs[i].value == value);
				mask |= 1U << i;
			}
		}
	}
	assert(feof(file) && cpus && mask == 31);
	fclose(file);
	printf("PERF_CPUINFO_OK cpus=%u\n", cpus);
	return 0;
}
