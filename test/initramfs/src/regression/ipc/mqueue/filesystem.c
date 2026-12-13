// SPDX-License-Identifier: MPL-2.0

#include <assert.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <unistd.h>

#define MQ_DIR "/dev/mqueue"
#define MQ_MAGIC 0x19800202

static char name[64];
static int owned;

static void cleanup(void)
{
	if (owned)
		mq_unlink(name);
}

static int listed(void)
{
	DIR *dir = opendir(MQ_DIR);
	struct dirent *entry;
	int found = 0;

	assert(dir);
	while ((entry = readdir(dir)))
		found += !strcmp(entry->d_name, name + 1);
	assert(closedir(dir) == 0);
	return found;
}

int main(void)
{
	struct statfs fs;
	struct stat st;
	struct mq_attr attr = { .mq_maxmsg = 4, .mq_msgsize = 16 };
	char path[128], buf[128] = { 0 };
	mqd_t old, fresh;
	ino_t ino;
	int fd;

	if (statfs(MQ_DIR, &fs) || fs.f_type != MQ_MAGIC) {
		puts("SKIP: mqueue is not mounted");
		return 0;
	}

	snprintf(name, sizeof(name), "/mq-fs-%ld", (long)getpid());
	snprintf(path, sizeof(path), MQ_DIR "%s", name);
	old = mq_open(name, O_CREAT | O_EXCL | O_RDWR | O_NONBLOCK, 0600, &attr);
	assert(old != (mqd_t)-1);
	owned = 1;
	assert(atexit(cleanup) == 0);
	assert(listed() == 1);
	assert(chmod(path, 0640) == 0);
	assert(stat(path, &st) == 0 && (st.st_mode & 0777) == 0640);
	ino = st.st_ino;
	assert(mq_send(old, "abc", 3, 0) == 0);
	fd = open(path, O_RDONLY);
	assert(fd >= 0);
	assert(read(fd, buf, sizeof(buf) - 1) > 0);
	assert(strncmp(buf, "QSIZE:3 ", 8) == 0);
	assert(close(fd) == 0);

	assert(unlink(path) == 0);
	owned = 0;
	assert(stat(path, &st) == -1 && errno == ENOENT);
	assert(mq_open(name, O_RDONLY) == (mqd_t)-1 && errno == ENOENT);
	fresh = mq_open(name, O_CREAT | O_EXCL | O_RDWR | O_NONBLOCK, 0600, &attr);
	assert(fresh != (mqd_t)-1);
	owned = 1;
	assert(stat(path, &st) == 0 && st.st_ino != ino);
	assert(mq_receive(old, buf, sizeof(buf), NULL) == 3);
	assert(!memcmp(buf, "abc", 3));
	assert(mq_receive(fresh, buf, sizeof(buf), NULL) == -1 && errno == EAGAIN);
	assert(mq_unlink(name) == 0);
	owned = 0;
	assert(stat(path, &st) == -1 && errno == ENOENT);
	assert(listed() == 0);
	assert(mq_close(old) == 0 && mq_close(fresh) == 0);
	puts("mqueue filesystem passed");
	return 0;
}
