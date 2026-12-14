// SPDX-License-Identifier: MPL-2.0
// Compare IRQ columns with /proc/stat and check completed block requests.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define CHECK(expr)                                                        \
	do {                                                               \
		if (!(expr)) {                                             \
			fprintf(stderr, "device_stats:%d: %s errno=%d\n",  \
				__LINE__, #expr, errno);                   \
			exit(1);                                           \
		}                                                          \
	} while (0)

typedef unsigned long long count_t;

static FILE *open_text(const char *path)
{
	FILE *f = fopen(path, "r");
	CHECK(f);
	return f;
}

static count_t total_irqs(void)
{
	FILE *f = open_text("/proc/stat");
	char line[16384];
	count_t total;
	while (fgets(line, sizeof(line), f)) {
		if (sscanf(line, "intr %llu", &total) == 1) {
			fclose(f);
			return total;
		}
	}
	CHECK(0);
	return 0;
}

static count_t irq_rows(int linux_mode)
{
	char line[16384];
	count_t start = total_irqs(), sum = 0;
	FILE *f = open_text("/proc/interrupts");
	CHECK(fgets(line, sizeof(line), f));
	int cpus = 0;
	for (char *p = strtok(line, " \t\n"); p; p = strtok(NULL, " \t\n")) {
		char name[32];
		snprintf(name, sizeof(name), "CPU%d", cpus++);
		CHECK(!strcmp(name, p));
	}
	CHECK(cpus == sysconf(_SC_NPROCESSORS_ONLN));
	int rows = 0, last = -1;
	while (fgets(line, sizeof(line), f)) {
		char *p;
		long irq = strtol(line, &p, 10);
		if (linux_mode && p == line)
			continue;
		CHECK(p != line && *p == ':' && irq > last);
		last = irq;
		p++;
		for (int i = 0; i < cpus; i++) {
			char *end;
			sum += strtoull(p, &end, 10);
			CHECK(p != end);
			p = end;
		}
		if (!linux_mode)
			CHECK(!p[strspn(p, " \t\n")]);
		rows++;
	}
	CHECK(!ferror(f) && rows && sum);
	fclose(f);
	count_t end = total_irqs();
	printf("DEVICE_IRQ cpus=%d rows=%d before=%llu sum=%llu after=%llu\n",
	       cpus, rows, start, sum, end);
	CHECK(sum <= end && (linux_mode || start <= sum));
	return sum;
}

struct stats {
	count_t fields[17];
};

static struct stats parse(FILE *f)
{
	struct stats s;
	for (int i = 0; i < 17; i++)
		CHECK(fscanf(f, "%llu", &s.fields[i]) == 1);
	int c;
	do {
		c = fgetc(f);
	} while (c == ' ' || c == '\t');
	CHECK(c == '\n');
	return s;
}

static struct stats ram_stats(void)
{
	FILE *f = open_text("/proc/diskstats");
	char name[128];
	unsigned int maj, min;
	struct stats result = { 0 };
	int found = 0;
	while (fscanf(f, "%u %u %127s", &maj, &min, name) == 3) {
		struct stats s = parse(f);
		if (strcmp(name, "ram0"))
			continue;
		CHECK(maj == 1 && min == 0);
		result = s;
		found++;
	}
	CHECK(found == 1 && feof(f));
	fclose(f);

	const char *paths[] = { "/sys/dev/block/1:0/stat",
				"/sys/block/ram0/stat",
				"/sys/class/block/ram0/stat" };
	for (size_t i = 0; i < 3; i++) {
		f = open_text(paths[i]);
		struct stats s = parse(f);
		CHECK(!memcmp(&result, &s, sizeof(s)));
		fclose(f);
	}
	CHECK(!result.fields[8]);
	return result;
}

static void *reader(void *unused)
{
	(void)unused;
	int fd = open("/dev/ram0", O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
	struct stat st;
	CHECK(fd >= 0 && !fstat(fd, &st) && S_ISBLK(st.st_mode) &&
	      major(st.st_rdev) == 1 && minor(st.st_rdev) == 0);
	char block[4096] __attribute__((aligned(4096)));
	for (int i = 0; i < 8; i++)
		CHECK(pread(fd, block, sizeof(block), i * 4096) == 4096);
	close(fd);
	return NULL;
}

static void check_ram(void)
{
	char line[4096];
	FILE *f = open_text("/proc/cmdline");
	CHECK(fgets(line, sizeof(line), f) &&
	      strstr(line, "asterinas.ramdisk_kib=8192") &&
	      !strstr(line, "mmc_write_partition"));
	fclose(f);
	f = open_text("/proc/mounts");
	while (fgets(line, sizeof(line), f))
		CHECK(!strstr(line, "/dev/mmcblk") && !strstr(line, "/dev/ram0"));
	fclose(f);
	struct stats before = ram_stats();
	pthread_t threads[4];
	for (int i = 0; i < 4; i++)
		CHECK(!pthread_create(&threads[i], NULL, reader, NULL));
	for (int i = 0; i < 4; i++)
		CHECK(!pthread_join(threads[i], NULL));
	struct stats after = ram_stats();
	CHECK(after.fields[0] == before.fields[0] + 32);
	CHECK(after.fields[2] == before.fields[2] + 256);
	CHECK(after.fields[4] == before.fields[4] &&
	      after.fields[6] == before.fields[6]);
	puts("DEVICE_RAM_PASS readers=4 reads=32 sectors=256 writes=0 active=0");
}

int main(int argc, char **argv)
{
	int linux_mode = argc == 2 && !strcmp(argv[1], "linux");
	int ram = argc == 2 && !strcmp(argv[1], "ram");
	CHECK(argc == 1 || linux_mode || ram);
	count_t before = irq_rows(linux_mode);
	if (ram)
		check_ram();
	usleep(100000);
	CHECK(irq_rows(linux_mode) > before);
	puts("DEVICE_STATS_PASS");
	return 0;
}
