// SPDX-License-Identifier: MPL-2.0
// Asterinas Milk-V Megrez (4-core SiFive P550 @ 1.8 GHz + PowerVR AXM-8-256 800MHz + VC8000D VPU Zero-Copy)
// Verified daily desktop & Bilibili smoothness profile.

// === Unified 2K (2560x1600) HiDPI Scaling ===
pref("layout.css.devPixelsPerPx", "1.25");

// === JS & WASM JIT ===
pref("javascript.options.baselinejit", true);
pref("javascript.options.ion", true);
pref("javascript.options.wasm_baselinejit", true);
pref("javascript.options.wasm_optimizingjit", true);

// === Process & Thread Budget (avoid 8-way thrashing on 4 physical P550 cores) ===
pref("dom.ipc.processCount", 2);
pref("layers.omtp.paint-workers", 2);

// === PowerVR Hardware WebRender + Zero-Copy VC8000D V4L2-DRM ===
pref("gfx.webrender.all", true);
pref("gfx.webrender.software", false);
pref("gfx.webrender.program-binary-disk", true);
pref("gfx.webrender.precache-shaders", true);
pref("layers.acceleration.force-enabled", true);
pref("layers.async-pan-zoom.enabled", true);
pref("widget.dmabuf.enabled", true);
pref("widget.dmabuf.force-enabled", true);
pref("media.hardware-video-decoding.enabled", true);
pref("media.hardware-video-decoding.force-enabled", true);
pref("media.ffmpeg.vaapi.force-surface-zero-copy", 1);

// === Codec Policy: hardware H.264/HEVC + fast JPEG/PNG; avoid scalar SW AV1/AVIF on non-RVV P550 ===
pref("media.hevc.enabled", true);
pref("media.av1.enabled", false);
pref("image.avif.enabled", false);
pref("image.mem.decode_bytes_at_a_time", 65536);

// === Eliminate High-Cost Compositing, DOM/AT-SPI Jank & Sluggish Scroll Tail ===
pref("accessibility.force_disabled", 1);
pref("layout.css.backdrop-filter.enabled", false);
pref("layout.frame_rate", 60);
pref("ui.prefersReducedMotion", 1);
pref("toolkit.cosmeticAnimations.enabled", false);
pref("toolkit.legacyUserProfileCustomizations.stylesheets", true);
pref("browser.tabs.animate", false);
pref("apz.overscroll.enabled", false);
pref("general.smoothScroll.mouseWheel.durationMaxMS", 80);
pref("general.smoothScroll.mouseWheel.durationMinMS", 40);
pref("mousewheel.default.delta_multiplier_y", 140);
pref("nglayout.initialpaint.delay", 0);

// === Disk Cache + JS Bytecode Cache (JSBC) so repeat visits skip re-parsing 2MB+ Vue/Webpack JS ===
pref("browser.cache.disk.enable", true);
pref("browser.cache.disk.capacity", 262144);
pref("browser.cache.disk_cache_ssl", true);
pref("browser.cache.memory.enable", true);
pref("browser.cache.memory.capacity", 131072);
pref("dom.script_loader.bytecode_cache.enabled", true);
pref("dom.script_loader.bytecode_cache.strategy", 0);

// === Networking ===
pref("network.dns.disableIPv6", true);
pref("network.dnsCacheEntries", 1024);
pref("network.dnsCacheExpiration", 3600);
pref("network.http.http3.enable", false);
pref("network.trr.mode", 5);
pref("browser.urlbar.speculativeConnect.enabled", true);

// === Disable Background Parent/DOM-Worker/Classifier Bloat ===
pref("browser.sessionstore.interval", 60000);
pref("media.autoplay.default", 5);
pref("privacy.trackingprotection.enabled", false);
pref("privacy.trackingprotection.socialtracking.enabled", false);
pref("toolkit.telemetry.enabled", false);
pref("toolkit.telemetry.unified", false);
pref("toolkit.telemetry.archive.enabled", false);
pref("toolkit.telemetry.bhrPing.enabled", false);
pref("datareporting.healthreport.uploadEnabled", false);
pref("datareporting.policy.dataSubmissionEnabled", false);
pref("datareporting.usage.uploadEnabled", false);
pref("browser.safebrowsing.malware.enabled", false);
pref("browser.safebrowsing.phishing.enabled", false);
pref("browser.safebrowsing.downloads.remote.enabled", false);
pref("browser.urlbar.quicksuggest.enabled", false);
pref("browser.translations.enable", false);
pref("browser.translations.automaticallyPopup", false);
pref("browser.ml.enable", false);
pref("browser.ml.chat.enabled", false);
pref("extensions.pocket.enabled", false);
pref("browser.newtabpage.activity-stream.feeds.section.topstories", false);
pref("browser.newtabpage.activity-stream.feeds.telemetry", false);
pref("browser.newtabpage.activity-stream.telemetry", false);
pref("browser.ping-centre.telemetry", false);
pref("services.settings.poll_interval", 86400);
