// The frame pacer: holds the game to its display's refresh rate with display
// sync (VSync) on, but without the queue of waiting frames that VSync builds.
//
// With display sync on and nothing else, a game a little faster than the
// display fills every drawable, and each frame waits behind the others: about
// 33 ms from the end of a frame to the screen. Bridgeplay's own frame limit
// waits at the wrong moment and keeps that queue. With display sync off, a
// frame shows as soon as it's ready, but the picture can tear.
//
// This keeps display sync on and starts each frame's last step a set time,
// the lead, before the refresh it's meant for. When each frame reached the
// screen (presentedTime) says where the refreshes are and how long the lead
// should be: a frame that misses its refresh makes it longer, and every 2000
// frames make it shorter, so it settles where about one frame in 2000 misses.
// If frames queue up behind a late one anyway, one slot is left empty so the
// queue can empty.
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
static void (*set_display_sync)(id, SEL, BOOL);
static mach_timebase_info_data_t timebase;
static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
static const void *paced_layer;
static double paced_area;
static uint64_t paced_last, last_slot, screen_asked;
static double fixed_fps, logged_hz;
// The refresh rate of the display the game's window is on, read on the main
// thread. 0 until it's known.
static double display_hz;
static bool screen_pending;
// Set once Bridgeplay's own frame limit has been turned on, from its in-game
// sidebar. From then on, Bridgeplay's limit is the only one, even if it's
// turned off again.
static _Atomic int bridgeplay_limits;
static void (*bridgeplay_probe)(int *, double *, int *, int *);

// What the screen said. All times are mach_absolute_time ticks.
// last_refresh: the latest refresh a frame was shown at.
// lead: how long before its refresh a frame's last step starts.
// generation: bumped when the window or the rate changes, or the refreshes are
// lost, so that word of frames from before doesn't count.
static uint64_t last_refresh, lead, lead_min, lead_max, step, interval;
static uint64_t generation, frame_seq, newest_seen, settle_until;
static uint64_t shown_count;
static unsigned late_run;
static bool last_missed, skip_slot, owns_sync;
// What the game last asked for, to give back when the pacer lets go.
static int game_sync = -1;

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

// Has the next frame ask for the screen again as soon as a window moves to
// another one, or a display's settings change. AppKit says so on the main
// thread. Asking every few seconds is only for what this misses.
static void watch_screens(void)
{
	static bool watching;
	SEL add = sel_registerName("addObserverForName:object:queue:usingBlock:");
	id center = send((id)objc_getClass("NSNotificationCenter"), "defaultCenter");
	if (watching || center == nil || !class_respondsToSelector(object_getClass(center), add))
		return;
	watching = true;
	CFStringRef names[] = {CFSTR("NSWindowDidChangeScreenNotification"),
			       CFSTR("NSApplicationDidChangeScreenParametersNotification")};
	for (int i = 0; i < 2; i++)
		((id (*)(id, SEL, id, id, id, id))objc_msgSend)(center, add, (id)names[i], nil, nil, (id) ^(id note) {
			os_unfair_lock_lock(&lock);
			screen_asked = 0;
			os_unfair_lock_unlock(&lock);
		});
}

// AppKit is only safe on the main thread. The game's window is on its own
// screen, which can differ from the main display. Wine makes the application;
// this only reads it, so that nothing here makes one first.
static void read_screen(void *layer)
{
	watch_screens();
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
	os_unfair_lock_lock(&lock);
	screen_pending = false;
	// Another window can be paced by now, maybe on another display. The next
	// frame asks again for that one.
	if (layer == paced_layer)
		display_hz = hz;
	os_unfair_lock_unlock(&lock);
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

// A frame reached the screen at shown (seconds, 0 if it never did). refresh is
// the refresh it was meant for, and counts says it started before that
// refresh. This is called on a Metal thread.
static void frame_shown(uint64_t gen, uint64_t seq, uint64_t refresh, bool counts, double shown)
{
	if (shown <= 0)
		return;
	uint64_t at = ticks(shown);
	os_unfair_lock_lock(&lock);
	if (gen != generation || seq < newest_seen || seq < settle_until) {
		os_unfair_lock_unlock(&lock);
		return;
	}
	newest_seen = seq + 1;
	if (at > last_refresh)
		last_refresh = at;
	// Before the refreshes were known, a frame had no refresh to make.
	if (refresh == 0) {
		os_unfair_lock_unlock(&lock);
		return;
	}
	bool missed = at > refresh + interval / 2;
	// A frame that started in time but missed its refresh means the next one
	// should start earlier, unless it only waited behind the frame before it,
	// which missed. Every 2000 frames, they start a little later, so the lead
	// settles where about one frame in 2000 misses.
	if (missed && counts && !last_missed)
		lead = lead + step < lead_max ? lead + step : lead_max;
	if (++shown_count % 2000 == 0)
		lead = lead > lead_min + step ? lead - step : lead_min;
	last_missed = missed;
	// Frames still showing late half a second on are queued behind each
	// other, a refresh or more from the screen. One slot left empty lets the
	// queue empty.
	late_run = missed ? late_run + 1 : 0;
	if (late_run >= 60) {
		late_run = 0;
		skip_slot = true;
	}
	os_unfair_lock_unlock(&lock);
}

// Forgets where the refreshes are and which frames missed them. The lead still
// fits the game, so it stays.
static void lose_refreshes(void)
{
	generation++;
	last_refresh = 0;
	newest_seen = settle_until = 0;
	late_run = 0;
	last_missed = skip_slot = false;
}

// Forgets everything the screen said, for a new window or rate.
static void start_over(void)
{
	lose_refreshes();
	last_slot = 0;
	lead = 0;
}

// The next slot at or after floor, lead before a refresh.
static uint64_t next_slot_after(uint64_t floor)
{
	uint64_t base = last_refresh - lead;
	int64_t gap = (int64_t)(floor - base);
	int64_t slots = gap >= 0 ? (gap + (int64_t)interval - 1) / (int64_t)interval : -(-gap / (int64_t)interval);
	return base + (uint64_t)(slots * (int64_t)interval);
}

static id paced_next_drawable(id layer, SEL selector)
{
	if (bridgeplay_limit_on()) {
		// Bridgeplay's limit took over: give the game's sync setting back,
		// so that Bridgeplay sees what the game asked for, not the pacer.
		int give_back = -1;
		os_unfair_lock_lock(&lock);
		if (owns_sync && (const void *)layer == paced_layer) {
			owns_sync = false;
			give_back = game_sync;
		}
		os_unfair_lock_unlock(&lock);
		if (give_back >= 0)
			set_display_sync(layer, sel_registerName("setDisplaySyncEnabled:"), give_back);
		return next_drawable(layer, selector);
	}
	uint64_t target = 0, refresh = 0, gen = 0, seq = 0;
	double area = drawable_area(layer);
	bool paced = false, counts = false, log_rate = false;
	int give_back = -1;
	os_unfair_lock_lock(&lock);
	// Read under the lock, so that it's never before a time another thread
	// stored.
	uint64_t now = mach_absolute_time();
	// One window: the largest that's drawing. A launcher or a splash that's
	// drawing at the same time isn't paced.
	if ((const void *)layer != paced_layer && paced_layer != NULL && now - paced_last < ticks(1.0) &&
	    area <= paced_area) {
		os_unfair_lock_unlock(&lock);
		return next_drawable(layer, selector);
	}
	if ((const void *)layer != paced_layer) {
		paced_layer = (const void *)layer;
		owns_sync = false;
		game_sync = -1;
		screen_asked = 0;
		start_over();
	}
	paced_area = area;
	paced_last = now;
	// Follow the window to another display, every few seconds or once AppKit
	// says that the screen changed.
	if (fixed_fps <= 0 && !screen_pending && (screen_asked == 0 || now - screen_asked > ticks(3.0))) {
		screen_pending = true;
		screen_asked = now;
		dispatch_async_f(dispatch_get_main_queue(), (void *)CFRetain((CFTypeRef)layer), read_screen);
	}
	double hz = fixed_fps > 0 ? fixed_fps : display_hz;
	if (hz >= 24 && hz <= 500) {
		paced = owns_sync = true;
		if (hz != logged_hz) {
			logged_hz = hz;
			log_rate = true;
			start_over();
			interval = ticks(1.0 / hz);
		}
		if (lead == 0) {
			lead = interval / 2;
			lead_min = ticks(0.0015);
			// With a longer lead, two frames are on their way while a third
			// is on the screen, and the game waits for a drawable.
			lead_max = interval;
		}
		// The refreshes are only known from frames shown in the last quarter
		// second, and only matter at the display's own rate.
		// A refresh can be reported a little ahead of now.
		if (last_refresh != 0 && (int64_t)(now - last_refresh) >= (int64_t)ticks(0.25))
			lose_refreshes();
		bool known = fixed_fps <= 0 && last_refresh != 0 && last_refresh < now + interval;
		if (!known) {
			// Slots just follow on.
			target = last_slot && now <= last_slot + interval ? last_slot + interval : now;
		} else {
			// One frame a slot. A frame that's a little late still takes the
			// slot it was late for, and a later one goes straight away.
			uint64_t floor = last_slot ? last_slot + interval / 2 : now - interval;
			if (skip_slot) {
				skip_slot = last_missed = false;
				late_run = 0;
				floor += interval;
				settle_until = frame_seq;
			}
			uint64_t late_ok = lead / 2 < interval / 4 ? lead / 2 : interval / 4;
			target = next_slot_after(floor);
			if (target + late_ok < now) {
				target = next_slot_after(now);
				if (target > now)
					target -= interval;
			}
			refresh = target + lead;
			counts = now < refresh;
		}
		last_slot = target;
		gen = generation;
		seq = frame_seq++;
	} else if (owns_sync) {
		owns_sync = false;
		give_back = game_sync;
	}
	os_unfair_lock_unlock(&lock);
	if (log_rate)
		fprintf(stderr, "justonmac pacer: pacing at %.2f Hz\n", hz);
	SEL sync = sel_registerName("setDisplaySyncEnabled:");
	if (give_back >= 0)
		set_display_sync(layer, sync, give_back);
	else if (paced && !((BOOL (*)(id, SEL))objc_msgSend)(layer, sel_registerName("displaySyncEnabled")))
		set_display_sync(layer, sync, YES);
	// A signal can end the wait early.
	while (target > mach_absolute_time() && mach_wait_until(target) == KERN_ABORTED)
		;
	id drawable = next_drawable(layer, selector);
	SEL handler = sel_registerName("addPresentedHandler:");
	if (paced && drawable != nil && class_respondsToSelector(object_getClass(drawable), handler)) {
		void (^shown)(id) = ^(id presented) {
			frame_shown(gen, seq, refresh, counts,
				    ((double (*)(id, SEL))objc_msgSend)(presented, sel_registerName("presentedTime")));
		};
		((void (*)(id, SEL, id))objc_msgSend)(drawable, handler, shown);
	}
	return drawable;
}

// While the pacer paces a window, its display sync stays on: the game's own
// setting turns it off, which would let the picture tear.
static void paced_set_display_sync(id layer, SEL selector, BOOL on)
{
	os_unfair_lock_lock(&lock);
	if ((const void *)layer == paced_layer) {
		game_sync = on;
		if (owns_sync && !atomic_load(&bridgeplay_limits))
			on = YES;
	}
	os_unfair_lock_unlock(&lock);
	set_display_sync(layer, selector, on);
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
	Method sync = layer ? class_getInstanceMethod(layer, sel_registerName("setDisplaySyncEnabled:")) : NULL;
	if (method == NULL || sync == NULL)
		return;
	// Nothing here talks to the window server: a process that does before
	// Wine names it shows in the Dock and the window list under the wrong name.
	// The rate is read on the main thread once the game draws.
	mach_timebase_info(&timebase);
	step = ticks(0.00025);
	bridgeplay_probe = (void (*)(int *, double *, int *, int *))dlsym(RTLD_DEFAULT, "np_framelimit_probe");
	set_display_sync = (void (*)(id, SEL, BOOL))method_setImplementation(sync, (IMP)paced_set_display_sync);
	next_drawable = (id (*)(id, SEL))method_setImplementation(method, (IMP)paced_next_drawable);
}
