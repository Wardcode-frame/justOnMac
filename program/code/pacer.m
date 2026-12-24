// The frame pacer: holds the game to its display's refresh rate without
// turning on display sync (VSync).
//
// Bridgeplay's own frame limit turns display sync on, so a frame that's even
// slightly late waits for the next refresh: at 120 Hz, a 9 ms frame shows as a
// 16.7 ms one. This waits for each frame's slot before the game asks for its
// next drawable instead. A late frame shows as soon as it's ready, and the
// next frame keeps its slot, so the average stays at the refresh rate.
//
// The launcher adds this to the game's process through Bridgeplay, which loads
// STEAM_DYLD_INSERT_LIBRARIES after its own overlay. JUSTONMAC_PACE_FPS sets a
// fixed rate, mainly for tests; 0 turns the pacer off.

#import <CoreGraphics/CoreGraphics.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import <mach/mach_time.h>
#import <objc/message.h>
#import <objc/runtime.h>
#import <os/lock.h>
#import <stdatomic.h>
#import <stdio.h>
#import <stdlib.h>

static id (*next_drawable)(id, SEL);
static mach_timebase_info_data_t timebase;
static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
static const void *paced_layer;
static uint64_t paced_last, next_slot, screen_asked;
static double fixed_fps;
// The refresh rate of the display the game's window is on, read on the main
// thread. 0 until it's known.
static _Atomic double display_hz;
static _Atomic int screen_pending;

static uint64_t ticks(double seconds)
{
	return (uint64_t)(seconds * 1e9 * timebase.denom / timebase.numer);
}

static double main_display_hz(void)
{
	CGDisplayModeRef mode = CGDisplayCopyDisplayMode(CGMainDisplayID());
	double rate = mode ? CGDisplayModeGetRefreshRate(mode) : 0;
	if (mode)
		CGDisplayModeRelease(mode);
	return rate;
}

// AppKit is only safe on the main thread. The game's window is on its own
// screen, which can differ from the main display. Wine makes the application;
// this only reads it, so that nothing here makes one first.
static void read_screen(void *unused)
{
	(void)unused;
	double hz = 0;
	id *ns_app = (id *)dlsym(RTLD_DEFAULT, "NSApp");
	id app = ns_app ? *ns_app : nil;
	id window = app ? ((id (*)(id, SEL))objc_msgSend)(app, sel_registerName("keyWindow")) : nil;
	if (window == nil && app != nil)
		window = ((id (*)(id, SEL))objc_msgSend)(app, sel_registerName("mainWindow"));
	id screen = window ? ((id (*)(id, SEL))objc_msgSend)(window, sel_registerName("screen")) : nil;
	SEL fps = sel_registerName("maximumFramesPerSecond");
	if (screen != nil && class_respondsToSelector(object_getClass(screen), fps))
		hz = (double)((long (*)(id, SEL))objc_msgSend)(screen, fps);
	if (hz <= 0)
		hz = main_display_hz();
	atomic_store(&display_hz, hz);
	atomic_store(&screen_pending, 0);
}

static id paced_next_drawable(id layer, SEL selector)
{
	uint64_t now = mach_absolute_time(), target = 0;
	os_unfair_lock_lock(&lock);
	// One window: another layer (a launcher, a splash) isn't paced while the
	// game's draws.
	if ((const void *)layer != paced_layer && paced_layer != NULL && now - paced_last < ticks(1.0)) {
		os_unfair_lock_unlock(&lock);
		return next_drawable(layer, selector);
	}
	if ((const void *)layer != paced_layer) {
		paced_layer = (const void *)layer;
		next_slot = 0;
	}
	paced_last = now;
	// Follow the window to another display every few seconds.
	if (fixed_fps <= 0 && (screen_asked == 0 || now - screen_asked > ticks(3.0)) &&
	    !atomic_exchange(&screen_pending, 1)) {
		screen_asked = now;
		dispatch_async_f(dispatch_get_main_queue(), NULL, read_screen);
	}
	double hz = fixed_fps > 0 ? fixed_fps : atomic_load(&display_hz);
	if (hz >= 24 && hz <= 500) {
		uint64_t interval = ticks(1.0 / hz);
		// The first frame, or more than a slot behind, such as after loading:
		// start again, rather than letting frames through back to back.
		if (next_slot == 0 || now > next_slot + interval)
			next_slot = now;
		target = next_slot;
		next_slot += interval;
	}
	os_unfair_lock_unlock(&lock);
	if (target > now)
		mach_wait_until(target);
	return next_drawable(layer, selector);
}

__attribute__((constructor)) static void pacer_load(void)
{
	const char *fps = getenv("JUSTONMAC_PACE_FPS");
	if (fps != NULL) {
		fixed_fps = atof(fps);
		if (fixed_fps <= 0)
			return;
	}
	Class layer = objc_getClass("CAMetalLayer");
	Method method = layer ? class_getInstanceMethod(layer, sel_registerName("nextDrawable")) : NULL;
	if (method == NULL)
		return;
	// Nothing here talks to the window server: a process that does before
	// Wine names it shows in the Dock and the window list under the wrong name.
	// The rate is read on the main thread once the game draws.
	mach_timebase_info(&timebase);
	next_drawable = (id (*)(id, SEL))method_setImplementation(method, (IMP)paced_next_drawable);
	fprintf(stderr, "justonmac pacer: on, %s\n", fps != NULL ? fps : "the display's refresh rate");
}
