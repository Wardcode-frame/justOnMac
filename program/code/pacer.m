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

#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import <mach/mach_time.h>
#import <objc/message.h>
#import <objc/runtime.h>
#import <os/lock.h>
#import <stdatomic.h>
#import <stdbool.h>
#import <stdio.h>
#import <stdlib.h>

static id (*next_drawable)(id, SEL);
static mach_timebase_info_data_t timebase;
static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
static const void *paced_layer;
static double paced_area;
static uint64_t paced_last, next_slot, screen_asked;
static double fixed_fps, logged_hz;
// The refresh rate of the display the game's window is on, read on the main
// thread. 0 until it's known.
static _Atomic double display_hz;
static _Atomic int screen_pending;
// Set once Bridgeplay's own frame limit has been turned on, from its in-game
// sidebar. From then on, Bridgeplay's limit is the only one, even if it's
// turned off again.
static _Atomic int bridgeplay_limits;
static void (*bridgeplay_probe)(int *, double *, int *, int *);

static uint64_t ticks(double seconds)
{
	return (uint64_t)(seconds * 1e9 * timebase.denom / timebase.numer);
}

// The display's exact rate, such as 59.94. Built-in displays with ProMotion
// report 0.
static double display_mode_hz(CGDirectDisplayID display)
{
	CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
	double rate = mode ? CGDisplayModeGetRefreshRate(mode) : 0;
	if (mode)
		CGDisplayModeRelease(mode);
	return rate;
}

static id send(id object, const char *selector)
{
	SEL sel = sel_registerName(selector);
	if (object == nil || !class_respondsToSelector(object_getClass(object), sel))
		return nil;
	return ((id (*)(id, SEL))objc_msgSend)(object, sel);
}

// The window a layer is drawn in: its view's, or the nearest layer above it
// that has a view.
static id layer_window(id layer)
{
	for (int depth = 0; layer != nil && depth < 8; depth++) {
		id window = send(send(layer, "delegate"), "window");
		if (window != nil)
			return window;
		layer = send(layer, "superlayer");
	}
	return nil;
}

// AppKit is only safe on the main thread. The game's window is on its own
// screen, which can differ from the main display. Wine makes the application;
// this only reads it, so that nothing here makes one first.
static void read_screen(void *layer)
{
	double hz = 0;
	id window = layer_window((id)layer);
	if (window == nil) {
		id *ns_app = (id *)dlsym(RTLD_DEFAULT, "NSApp");
		id app = ns_app ? *ns_app : nil;
		window = send(app, "keyWindow");
		if (window == nil)
			window = send(app, "mainWindow");
	}
	id screen = send(window, "screen");
	id number = screen ? ((id (*)(id, SEL, id))objc_msgSend)(send(screen, "deviceDescription"),
								 sel_registerName("objectForKey:"),
								 (id)CFSTR("NSScreenNumber"))
			   : nil;
	if (number != nil)
		hz = display_mode_hz((CGDirectDisplayID)((unsigned (*)(id, SEL))objc_msgSend)(
			number, sel_registerName("unsignedIntValue")));
	// maximumFramesPerSecond is a whole number, so it's only used when the
	// display doesn't give its exact rate.
	SEL fps = sel_registerName("maximumFramesPerSecond");
	if (hz <= 0 && screen != nil && class_respondsToSelector(object_getClass(screen), fps))
		hz = (double)((long (*)(id, SEL))objc_msgSend)(screen, fps);
	if (hz <= 0)
		hz = display_mode_hz(CGMainDisplayID());
	atomic_store(&display_hz, hz);
	atomic_store(&screen_pending, 0);
	CFRelease(layer);
}

static double drawable_area(id layer)
{
	CGSize size = ((CGSize (*)(id, SEL))objc_msgSend)(layer, sel_registerName("drawableSize"));
	return size.width * size.height;
}

static bool bridgeplay_limit_on(void)
{
	if (atomic_load(&bridgeplay_limits))
		return true;
	int mode = 0;
	if (bridgeplay_probe != NULL)
		bridgeplay_probe(&mode, NULL, NULL, NULL);
	if (mode == 0)
		return false;
	atomic_store(&bridgeplay_limits, 1);
	fprintf(stderr, "justonmac pacer: off, Bridgeplay's frame limit is on\n");
	return true;
}

static id paced_next_drawable(id layer, SEL selector)
{
	if (bridgeplay_limit_on())
		return next_drawable(layer, selector);
	uint64_t now = mach_absolute_time(), target = 0;
	double area = drawable_area(layer);
	os_unfair_lock_lock(&lock);
	// One window: the largest that's drawing. A launcher or a splash that's
	// drawing at the same time isn't paced.
	if ((const void *)layer != paced_layer && paced_layer != NULL && now - paced_last < ticks(1.0) &&
	    area <= paced_area) {
		os_unfair_lock_unlock(&lock);
		return next_drawable(layer, selector);
	}
	if ((const void *)layer != paced_layer) {
		paced_layer = (const void *)layer;
		next_slot = 0;
	}
	paced_area = area;
	paced_last = now;
	// Follow the window to another display every few seconds.
	if (fixed_fps <= 0 && (screen_asked == 0 || now - screen_asked > ticks(3.0)) &&
	    !atomic_exchange(&screen_pending, 1)) {
		screen_asked = now;
		dispatch_async_f(dispatch_get_main_queue(), (void *)CFRetain((CFTypeRef)layer), read_screen);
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
		if (hz != logged_hz) {
			logged_hz = hz;
			fprintf(stderr, "justonmac pacer: pacing at %.2f Hz\n", hz);
		}
	}
	os_unfair_lock_unlock(&lock);
	// A signal can end the wait early.
	while (target > mach_absolute_time() && mach_wait_until(target) == KERN_ABORTED)
		;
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
	bridgeplay_probe = (void (*)(int *, double *, int *, int *))dlsym(RTLD_DEFAULT, "np_framelimit_probe");
	next_drawable = (id (*)(id, SEL))method_setImplementation(method, (IMP)paced_next_drawable);
}
