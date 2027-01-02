// SPDX-License-Identifier: MPL-2.0
//
// Lightweight PowerVR EGL probe helper for Firefox 153 glxtest (-f <fd>).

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
    if (access("/dev/dri/renderD129", F_OK) == 0 && (!e || e[0] != '0')) {
        dprintf(fd,
            "DRI_DRIVER\npvr\n"
            "DRM_RENDERDEVICE\n/dev/dri/renderD129\n"
            "VENDOR\nImagination Technologies\n"
            "RENDERER\nPowerVR B-Series AXM-8-256\n"
            "VERSION\nOpenGL ES 3.2\n"
            "TEST_TYPE\nEGL\n");
        return 0;
    }
    execv("/usr/lib/firefox-esr/glxtest.orig", argv);
    return 1;
}
