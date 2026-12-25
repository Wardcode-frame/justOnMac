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
// the lead, before the refresh it's meant for. Each frame is meant for the
// refresh after the one that the frame before it gets. That is worked out from
// when frames started, and corrected once the screen says when each was shown
// (presentedTime).
//
// The lead is at least 8 ms. A frame that misses its refresh makes it a little
// longer, up to one refresh, and every 2000 frames make it a little shorter
// again.
//
// After a frame that starts late or misses its refresh, the next 360 are a
// burst: they start 17 ms ahead, or just under two refreshes if that's shorter.
// That's about two refreshes at 120 Hz, which keeps one finished frame waiting
// for the screen and hides the next late one. At 60 Hz it's about one, and
// frames that still miss in a burst make it longer, up to just under two: a GPU
// that needs over a refresh for a frame has to work on two at once. A burst
// adds latency, so the lead goes back to normal once 360 frames pass without
// trouble.
//
// With two drawables instead of three, frames never start more than one refresh
// ahead: no drawable is free before that.
//
// The launcher adds this to the game's process through Bridgeplay, which loads
// STEAM_DYLD_INSERT_LIBRARIES after its own overlay.

#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import <mach/mach_time.h>
#import <objc/message.h>
#import <objc/runtime.h>
#import <os/lock.h>
#import <pthread.h>
#import <stdatomic.h>
#import <stdbool.h>
#import <stdio.h>
#import <stdlib.h>
#import <string.h>

static id (*next_drawable)(id, SEL);
static void (*set_display_sync)(id, SEL, BOOL);
static mach_timebase_info_data_t timebase;
static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
static const void *paced_layer;
static double paced_area;
static uint64_t paced_last, last_slot, screen_asked;
static double logged_hz;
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
// lead: how long before its refresh a frame's last step starts, outside a burst.
// generation: bumped when the window or the rate changes, or the refreshes are
// lost, so that word of frames from before doesn't count.
static uint64_t last_refresh, lead, lead_min, lead_max, step, interval;
static uint64_t generation, frame_seq, newest_seen;
static uint64_t shown_count;
static bool last_missed;
// burst_until: after trouble, frames before this one start lead_burst ahead.
// It's burst_min when a burst starts, or lead if that's longer, and at most
// burst_max.
// need: how long before its refresh a frame must start to make it.
// late_max: a frame that starts later than this after its slot is trouble.
#define BURST_FRAMES 360
static uint64_t lead_burst, burst_min, burst_max, burst_until, need, late_max;
// How many drawables the paced window has.
static unsigned long drawables;
// The latest frames: when each started, and the refresh it was or should be
// shown at.
#define RECENT 16
static struct {
	uint64_t begun, refresh;
} recent[RECENT];
// The key for what a layer's game last asked for, which only layers whose
// display sync the pacer holds on have. It's kept with the layer, so that the
// game gets it back when the pacer lets go, even if another layer is paced now.
static const char game_sync;
// Held while a layer's display sync changes, from reading game_sync until the
// real setting is made, so that two threads can't make theirs in the wrong
// order. It's recursive in case the real setter comes back to the pacer's. The
// other lock can be taken while this one is held, but not the other way around.
static pthread_mutex_t sync_lock = PTHREAD_RECURSIVE_MUTEX_INITIALIZER;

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

static bool can_pace(double hz)
{
	return hz >= 24 && hz <= 500;
}

// Holds a layer's display sync on if it's paced, or gives it back as the game
// last asked for. That's decided here, as another thread can have changed it
// since the caller looked.
static void update_sync(id layer)
{
	pthread_mutex_lock(&sync_lock);
	os_unfair_lock_lock(&lock);
	bool hold = (const void *)layer == paced_layer && can_pace(display_hz) && !atomic_load(&bridgeplay_limits);
	os_unfair_lock_unlock(&lock);
	id asked = objc_getAssociatedObject(layer, &game_sync);
	if (hold || asked != nil) {
		bool on = ((BOOL (*)(id, SEL))objc_msgSend)(layer, sel_registerName("displaySyncEnabled"));
		if (!hold)
			objc_setAssociatedObject(layer, &game_sync, nil, OBJC_ASSOCIATION_ASSIGN);
		else if (asked == nil)
			objc_setAssociatedObject(layer, &game_sync, (id)(on ? kCFBooleanTrue : kCFBooleanFalse),
						 OBJC_ASSOCIATION_ASSIGN);
		bool wanted = hold || asked == (id)kCFBooleanTrue;
		if (on != wanted)
			set_display_sync(layer, sel_registerName("setDisplaySyncEnabled:"), wanted);
	}
	pthread_mutex_unlock(&sync_lock);
}

// 2 or 3.
static unsigned long drawable_count(id layer)
{
	SEL count = sel_registerName("maximumDrawableCount");
	return class_respondsToSelector(object_getClass(layer), count)
		       ? ((unsigned long (*)(id, SEL))objc_msgSend)(layer, count)
		       : 3;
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

// The first refresh at or after a time.
static uint64_t refresh_after(uint64_t time)
{
	int64_t gap = (int64_t)(time - last_refresh);
	int64_t count = gap >= 0 ? (gap + (int64_t)interval - 1) / (int64_t)interval : -(-gap / (int64_t)interval);
	return last_refresh + (uint64_t)(count * (int64_t)interval);
}

// Halfway from a refresh to the next. Refreshes aren't reported at exactly even
// times, so a time belongs to a later refresh once it's past this.
static uint64_t halfway_after(uint64_t refresh)
{
	return refresh + interval / 2;
}

// Works out again which refresh each frame from seq on gets: the first after
// the frame before it that it started early enough for.
static void follow(uint64_t seq)
{
	for (; seq < frame_seq; seq++) {
		uint64_t soonest = recent[seq % RECENT].begun + need;
		uint64_t before = recent[(seq + RECENT - 1) % RECENT].refresh;
		if (before != 0 && (int64_t)(halfway_after(before) - soonest) > 0)
			soonest = halfway_after(before);
		recent[seq % RECENT].refresh = refresh_after(soonest);
	}
}

// Frame seq was late: the ones after it are a burst.
static void trouble(uint64_t seq)
{
	if (seq + 1 + BURST_FRAMES > burst_until)
		burst_until = seq + 1 + BURST_FRAMES;
}

// A frame reached the screen at shown (seconds, 0 if it never did). refresh is
// the refresh it was meant for, and burst says it was due to start
// lead_burst before that, not lead. This is called on a Metal thread.
static void frame_shown(uint64_t gen, uint64_t seq, uint64_t refresh, bool burst, double shown)
{
	if (shown <= 0)
		return;
	uint64_t at = ticks(shown);
	os_unfair_lock_lock(&lock);
	if (gen != generation || seq < newest_seen) {
		os_unfair_lock_unlock(&lock);
		return;
	}
	newest_seen = seq + 1;
	if (at > last_refresh)
		last_refresh = at;
	if (seq + RECENT > frame_seq) {
		recent[seq % RECENT].refresh = at;
		follow(seq + 1);
	}
	// Before the refreshes were known, a frame had no refresh to make.
	if (refresh == 0) {
		os_unfair_lock_unlock(&lock);
		return;
	}
	bool missed = at > halfway_after(refresh);
	// A frame outside a burst that missed its refresh means the next one
	// should start earlier, unless it only waited behind the frame before it,
	// which missed. Every 2000 frames, they start a little later, so the lead
	// settles where about one frame in 2000 misses.
	// In a burst, every miss counts: with a busy GPU, each frame waits behind
	// the one before it, until they start early enough to keep it busy.
	if (missed && burst)
		lead_burst = lead_burst + 4 * step < burst_max ? lead_burst + 4 * step : burst_max;
	else if (missed && !last_missed)
		lead = lead + step < lead_max ? lead + step : lead_max;
	if (++shown_count % 2000 == 0)
		lead = lead > lead_min + step ? lead - step : lead_min;
	last_missed = missed;
	if (missed)
		trouble(frame_seq);
	os_unfair_lock_unlock(&lock);
}

// Forgets where the refreshes are, which ones frames got, and any burst. The
// lead still fits the game, so it stays.
static void lose_refreshes(void)
{
	generation++;
	last_refresh = 0;
	newest_seen = burst_until = 0;
	last_missed = false;
	memset(recent, 0, sizeof(recent));
}

// Forgets everything the screen said, for a new window or rate.
static void start_over(void)
{
	lose_refreshes();
	last_slot = 0;
	lead = 0;
}

static id paced_next_drawable(id layer, SEL selector)
{
	if (bridgeplay_limit_on()) {
		// Bridgeplay's limit took over: give the game's sync setting back,
		// so that Bridgeplay sees what the game asked for, not the pacer.
		update_sync(layer);
		return next_drawable(layer, selector);
	}
	uint64_t target = 0, refresh = 0, gen = 0, seq = 0;
	double area = drawable_area(layer);
	unsigned long count = drawable_count(layer);
	bool paced = false, burst = false, log_rate = false;
	os_unfair_lock_lock(&lock);
	// Read under the lock, so that it's never before a time another thread
	// stored.
	uint64_t now = mach_absolute_time();
	// One window: the largest that's drawing. A launcher or a splash that's
	// drawing at the same time isn't paced.
	if ((const void *)layer != paced_layer && paced_layer != NULL && now - paced_last < ticks(1.0) &&
	    area <= paced_area) {
		os_unfair_lock_unlock(&lock);
		update_sync(layer);
		return next_drawable(layer, selector);
	}
	if ((const void *)layer != paced_layer) {
		paced_layer = (const void *)layer;
		screen_asked = 0;
		start_over();
	}
	paced_area = area;
	paced_last = now;
	// Follow the window to another display, every few seconds or once AppKit
	// says that the screen changed.
	if (!screen_pending && (screen_asked == 0 || now - screen_asked > ticks(3.0))) {
		screen_pending = true;
		screen_asked = now;
		dispatch_async_f(dispatch_get_main_queue(), (void *)CFRetain((CFTypeRef)layer), read_screen);
	}
	double hz = display_hz;
	if (can_pace(hz)) {
		paced = true;
		if (hz != logged_hz || count != drawables) {
			log_rate = hz != logged_hz;
			logged_hz = hz;
			drawables = count;
			start_over();
			interval = ticks(1.0 / hz);
		}
		if (lead == 0) {
			// Below two refreshes with three drawables, or one with two, so
			// that a drawable is free.
			burst_max = (drawables < 3 ? 1 : 2) * interval - step;
			burst_min = ticks(0.017) < burst_max ? ticks(0.017) : burst_max;
			lead_min = ticks(0.008) < burst_max ? ticks(0.008) : burst_max;
			lead_max = interval > lead_min ? interval : lead_min;
			if (lead_max > burst_max)
				lead_max = burst_max;
			lead = interval / 2 > lead_min ? interval / 2 : lead_min;
			late_max = ticks(0.0015);
			// Only shorter for displays over about 275 Hz.
			need = ticks(0.0055) < lead_min - late_max ? ticks(0.0055) : lead_min - late_max;
		}
		// The refreshes are only known from frames shown in the last quarter
		// second, and only matter at the display's own rate.
		// A refresh can be reported a little ahead of now.
		if (last_refresh != 0 && (int64_t)(now - last_refresh) >= (int64_t)ticks(0.25))
			lose_refreshes();
		bool known = last_refresh != 0 && last_refresh < now + interval;
		if (!known) {
			// Slots just follow on.
			target = last_slot && now <= last_slot + interval ? last_slot + interval : now;
		} else {
			// One frame a refresh: each is meant for the one after the frame
			// before it. A late frame keeps its refresh while it can still make
			// it, and a later one takes the first it can make and goes straight
			// away.
			uint64_t before = recent[(frame_seq + RECENT - 1) % RECENT].refresh;
			uint64_t soonest = refresh_after(now + need);
			// The next burst starts afresh, but never later than other frames.
			if (frame_seq >= burst_until)
				lead_burst = burst_min;
			if (lead_burst < lead)
				lead_burst = lead;
			if (before != 0) {
				refresh = refresh_after(halfway_after(before));
				uint64_t ahead = frame_seq < burst_until ? lead_burst : lead;
				if ((int64_t)(now - (refresh - ahead)) > (int64_t)late_max)
					trouble(frame_seq);
			}
			burst = frame_seq < burst_until;
			bool too_late = before == 0 || (int64_t)(soonest - halfway_after(refresh)) > 0;
			if (too_late)
				refresh = soonest;
			target = refresh - (burst ? lead_burst : lead);
			if (too_late && target > now)
				target = now;
		}
		last_slot = target;
		gen = generation;
		seq = frame_seq++;
		recent[seq % RECENT].begun = target > now ? target : now;
		recent[seq % RECENT].refresh = refresh ? refresh : target + lead;
	}
	os_unfair_lock_unlock(&lock);
	if (log_rate)
		fprintf(stderr, "justonmac pacer: pacing at %.2f Hz\n", hz);
	update_sync(layer);
	// A signal can end the wait early.
	while (target > mach_absolute_time() && mach_wait_until(target) == KERN_ABORTED)
		;
	id drawable = next_drawable(layer, selector);
	if (refresh != 0) {
		// The wait can end late, or there was no free drawable.
		os_unfair_lock_lock(&lock);
		uint64_t got = mach_absolute_time();
		if (gen == generation && seq + RECENT > frame_seq) {
			if ((int64_t)(got - target) > (int64_t)late_max)
				trouble(seq);
			recent[seq % RECENT].begun = got;
			follow(seq);
		}
		os_unfair_lock_unlock(&lock);
	}
	SEL handler = sel_registerName("addPresentedHandler:");
	if (paced && drawable != nil && class_respondsToSelector(object_getClass(drawable), handler)) {
		void (^shown)(id) = ^(id presented) {
			frame_shown(gen, seq, refresh, burst,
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
	pthread_mutex_lock(&sync_lock);
	if (objc_getAssociatedObject(layer, &game_sync) != nil) {
		objc_setAssociatedObject(layer, &game_sync, (id)(on ? kCFBooleanTrue : kCFBooleanFalse),
					 OBJC_ASSOCIATION_ASSIGN);
		on = YES;
	}
	set_display_sync(layer, selector, on);
	pthread_mutex_unlock(&sync_lock);
}

__attribute__((constructor)) static void pacer_load(void)
{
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
