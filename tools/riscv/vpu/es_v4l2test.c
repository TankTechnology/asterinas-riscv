// SPDX-License-Identifier: MPL-2.0
//
// Lightweight VC8000D V4L2 capability probe helper for Firefox 153 v4l2test (-f <fd>).

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    int fd = 1;
    for (int i = 1; i < argc - 1; i++) {
        if (strcmp(argv[i], "-f") == 0 || strcmp(argv[i], "--fd") == 0) {
            fd = atoi(argv[i + 1]);
        }
    }
    const char *e = getenv("ES_FIREFOX_V4L2");
    if (access("/dev/es_vdec", F_OK) == 0 && (!e || e[0] != '0')) {
        dprintf(fd,
            "V4L2_SPLANE\nFALSE\n"
            "V4L2_MPLANE\nTRUE\n"
            "V4L2_CAPTURE_FMTS\n NV12 YU12\n"
            "V4L2_OUTPUT_FMTS\n H264 HEVC\n"
            "V4L2_SUPPORTED\nTRUE\n");
        return 0;
    }
    execv("/usr/lib/firefox-esr/v4l2test.orig", argv);
    return 1;
}
