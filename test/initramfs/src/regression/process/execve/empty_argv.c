// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* Linux commit dcd46d897adb: empty argv becomes one empty string. */
int main(int argc, char **argv, char **envp)
{
	const char *mode = getenv("EMPTY_ARGV_TEST");
	if (argc == 0) {
		fputs("empty argument vector reached userspace\n", stderr);
		return 1;
	}
	if (mode && !strcmp(mode, "elf"))
		return !(argc == 1 && argv[0] && !argv[0][0] && !argv[1] &&
			 envp[0] && !strcmp(envp[0], "EMPTY_ARGV_TEST=elf") &&
			 !envp[1]);
	if (mode && !strcmp(mode, "script")) {
		const char *expected = getenv("EXPECTED_SCRIPT");
		return !(expected && argc == 3 &&
			 !strcmp(argv[1], "script-child") &&
			 !strcmp(argv[2], expected) && !argv[3]);
	}
	if (mode && !strcmp(mode, "control"))
		return !(argc == 2 && !strcmp(argv[0], "custom-name") &&
			 !strcmp(argv[1], "payload") && !argv[2]);
	if (argv[0] && !argv[0][0] && !envp[0])
		return !(argc == 1 && !argv[1]);

	alarm(20);
	char executable[PATH_MAX];
	ssize_t length =
		readlink("/proc/self/exe", executable, sizeof(executable) - 1);
	assert(length > 0 && length < (ssize_t)sizeof(executable) - 1);
	executable[length] = '\0';
	int executable_fd = open(executable, O_RDONLY);
	assert(executable_fd >= 0);

	char directory[] = "/tmp/empty-argv-XXXXXX";
	assert(mkdtemp(directory));
	char script[PATH_MAX], contents[PATH_MAX + 32];
	assert(snprintf(script, sizeof(script), "%s/script", directory) > 0);
	int script_fd = open(script, O_WRONLY | O_CREAT | O_EXCL, 0700);
	assert(script_fd >= 0);
	int size = snprintf(contents, sizeof(contents), "#!%s script-child\n",
			    executable);
	assert(size > 0 && size < (int)sizeof(contents));
	assert(write(script_fd, contents, size) == size);
	assert(close(script_fd) == 0);

	int failures = 0;
	for (int test = 0; test < 10; test++) {
		pid_t child = fork();
		assert(child >= 0);
		if (child == 0) {
			char expected[PATH_MAX + 32];
			snprintf(expected, sizeof(expected),
				 "EXPECTED_SCRIPT=%s", script);
			char *elf_env[] = { "EMPTY_ARGV_TEST=elf", NULL };
			char *script_env[] = { "EMPTY_ARGV_TEST=script",
					       expected, NULL };
			char *control_env[] = { "EMPTY_ARGV_TEST=control",
						NULL };
			char *empty[] = { NULL };
			char *control[] = { "custom-name", "payload", NULL };
			char **arguments = (test % 2) ? empty : NULL;
			if (test < 3) {
				syscall(SYS_execve, executable, arguments,
					test == 2 ? NULL : elf_env);
			} else if (test < 5) {
				syscall(SYS_execveat, executable_fd, "",
					arguments, elf_env, AT_EMPTY_PATH);
			} else if (test < 7) {
				syscall(SYS_execve, script, arguments,
					script_env);
			} else if (test == 7) {
				syscall(SYS_execve, executable, control,
					control_env);
			} else {
				long result = syscall(
					SYS_execve, executable,
					test == 8 ? (char **)1 : empty,
					test == 9 ? (char **)1 : elf_env);
				_exit(result == -1 && errno == EFAULT ? 0 : 1);
			}
			perror("execve/execveat");
			_exit(1);
		}
		int status;
		pid_t waited;
		do {
			waited = waitpid(child, &status, 0);
		} while (waited < 0 && errno == EINTR);
		assert(waited == child);
		if (!WIFEXITED(status) || WEXITSTATUS(status)) {
			fprintf(stderr,
				"empty argv case %d failed: status=%d\n", test,
				status);
			failures++;
		}
	}
	assert(close(executable_fd) == 0);
	assert(unlink(script) == 0);
	assert(rmdir(directory) == 0);
	if (failures)
		return 1;
	puts("EMPTY_ARGV_PASS cases=10");
	return 0;
}
