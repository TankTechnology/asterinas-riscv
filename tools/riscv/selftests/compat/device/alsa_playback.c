// SPDX-License-Identifier: MPL-2.0
// Use with a null-backed virtio-sound device. Without a device no nodes should appear.
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <sound/asound.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define PCM "/dev/snd/pcmC0D0p"
#define CTL "/dev/snd/controlC0"
#define CHECK(x) do { if (!(x)) { perror(#x); return 1; } } while (0)

int main(void)
{
	int ctl = open(CTL, O_RDONLY);
	if (ctl < 0) {
		CHECK(errno == ENOENT && access(PCM, F_OK) < 0 && errno == ENOENT);
		puts("ALSA_ABSENT_PASS");
		return 0;
	}
	struct snd_ctl_card_info info;
	CHECK(!ioctl(ctl, SNDRV_CTL_IOCTL_CARD_INFO, &info));
	CHECK(info.card == 0 && !memcmp(info.id, "virtio-sound", 12));
	CHECK(!close(ctl));
	for (int round = 1; round <= 3; round++) {
		int fd = open(PCM, O_WRONLY);
		CHECK(fd >= 0);
		CHECK(open(PCM, O_WRONLY | O_NONBLOCK) < 0 && errno == EBUSY);
		int version;
		CHECK(!ioctl(fd, SNDRV_PCM_IOCTL_PVERSION, &version) && version);
		struct snd_pcm_hw_params hw = { .rmask = UINT_MAX };
		memset(hw.masks, 0xff, sizeof(hw.masks));
		for (unsigned i = 0; i < sizeof(hw.intervals) / sizeof(hw.intervals[0]); i++)
			hw.intervals[i].max = UINT_MAX;
		struct snd_interval *rate = hw.intervals + (SNDRV_PCM_HW_PARAM_RATE -
			SNDRV_PCM_HW_PARAM_FIRST_INTERVAL);
		rate->max = 44100;
		CHECK(ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS, &hw) < 0 && errno == EINVAL);
		rate->max = UINT_MAX;
		CHECK(!ioctl(fd, SNDRV_PCM_IOCTL_HW_REFINE, &hw));
		CHECK(rate->min == 48000 && rate->max == 48000);
		CHECK(!ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS, &hw));
		CHECK(!ioctl(fd, SNDRV_PCM_IOCTL_PREPARE));
		short frames[512][2] = { 0 };
		frames[12][0] = round;
		struct snd_xferi xfer = { .buf = frames, .frames = 512 };
		CHECK(!ioctl(fd, SNDRV_PCM_IOCTL_WRITEI_FRAMES, &xfer));
		CHECK(xfer.result == 512);
		CHECK(!ioctl(fd, SNDRV_PCM_IOCTL_DRAIN));
		CHECK(!ioctl(fd, SNDRV_PCM_IOCTL_HW_FREE));
		CHECK(!close(fd));
		printf("ALSA_PASS round=%d frames=512 rate=48000\n", round);
	}
	return 0;
}
