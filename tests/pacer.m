// Tests the frame pacer (program/code/pacer.m) with a simulated game, display
// and clock, so minutes of frames take a moment and is the same every time.
// tests.rs builds this and runs it.
//
// The pacer's own source is included below, unchanged. Only what it asks macOS
// for is replaced: the time, waiting, the display's rate and CAMetalLayer.
// Each scenario runs in its own process, so that it starts with a new pacer,
// and a crash or a hang only fails that one. Set PACER_VERBOSE to see numbers.
//
// The game works on a frame, asks for a drawable, and starts the next frame
// while the GPU does the last step of this one. With display sync on, the
// display shows the oldest finished frame at each refresh. A window has three
// drawables, or two, and one is only free again once the frame after it is shown.

#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import <mach/mach_time.h>
#import <objc/NSObject.h>
#import <objc/message.h>
#import <objc/runtime.h>
#import <os/lock.h>
#import <pthread.h>
#import <signal.h>
#import <stdatomic.h>
#import <stdbool.h>
#import <stdio.h>
#import <stdlib.h>
#import <string.h>
#import <sys/wait.h>
#import <unistd.h>

static uint64_t sim_absolute_time(void);
static kern_return_t sim_wait_until(uint64_t target);
static kern_return_t sim_timebase_info(mach_timebase_info_t info);
static void sim_async(dispatch_queue_t queue, void *context, dispatch_function_t work);
static double sim_mode_rate(CGDisplayModeRef mode);
static Class sim_class(const char *name);

#define mach_absolute_time sim_absolute_time
#define mach_wait_until sim_wait_until
#define mach_timebase_info(info) sim_timebase_info(info)
#define dispatch_async_f sim_async
#define CGMainDisplayID() 1
#define CGDisplayCopyDisplayMode(display) ((CGDisplayModeRef)(uintptr_t)(display))
#define CGDisplayModeGetRefreshRate sim_mode_rate
#define CGDisplayModeRelease(mode) ((void)(mode))
#define objc_getClass sim_class
#include "../program/code/pacer.m"
#undef objc_getClass

// ---- The simulation. Times are in nanoseconds. ----

#define MS 1000000LL
#define SECOND 1000000000LL
#define DRAWABLES 3
#define MAX_FRAMES 100000

typedef struct {
	int64_t asked, begun, ready, shown; // begun: when the pacer let it start.
} Frame;

@interface Drawable : NSObject {
@public
	void (^handler)(id);
	int64_t shown, tell_at;
	int frame;
	bool busy;
}
@end

@interface Layer : NSObject {
@public
	Drawable *drawables[DRAWABLES], *queue[DRAWABLES], *on_screen;
	int queued, frame_count;
	int count; // How many of the drawables it has: 2 or 3.
	double width;
	double hz; // What this window's display says, if it isn't the simulated one.
	BOOL sync;
	Frame *frames;
}
- (id)nextDrawable;
- (void)setDisplaySyncEnabled:(BOOL)on;
@end

@interface Center : NSObject
@end

static struct {
	int64_t now, next_refresh, period;
	double longest_wait; // In the pacer's own refreshes.
	double reported_hz;
	mach_timebase_info_data_t timebase;
	uint64_t random;
	int waits;
	Layer *layers[4];
	int layer_count;
	dispatch_function_t main_work;
	void *main_context;
	int64_t main_at, main_delay;
	// What AppKit calls when a window moves to another display.
	void (^screen_changed)(id);
	// What the screen says about frames: how many of 100 have no time, and
	// whether it says anything at all.
	int no_time_percent;
	bool silent;
	// How far ahead of the clock the times it gives are.
	int64_t ahead;
	// Every so many waits, one ends this much late.
	int late_every;
	int64_t late_by;
	// Each window's game only turns display sync off once, before it draws.
	bool asks_once;
	bool loaded, could_tear;
	// Has another thread draw a frame just before the next display sync
	// setting is made. frame_drawn is set once it has.
	bool draw_during_sync;
	pthread_t other_thread;
	_Atomic bool frame_drawn;
} sim;

static bool failed;
#define CHECK(ok, ...)                                                                                                 \
	do {                                                                                                           \
		if (!(ok)) {                                                                                           \
			failed = true;                                                                                 \
			printf("    line %d: %s: ", __LINE__, #ok);                                                    \
			printf(__VA_ARGS__);                                                                           \
			printf("\n");                                                                                  \
		}                                                                                                      \
	} while (0)

// Between low and high, the same every run.
static int64_t between(int64_t low, int64_t high)
{
	sim.random = sim.random * 6364136223846793005ULL + 1442695040888963407ULL;
	return low + (int64_t)((double)(sim.random >> 32) / 4294967296.0 * (double)(high - low));
}

static uint64_t sim_absolute_time(void)
{
	return (uint64_t)sim.now * sim.timebase.denom / sim.timebase.numer;
}

static kern_return_t sim_timebase_info(mach_timebase_info_t info)
{
	*info = sim.timebase;
	return KERN_SUCCESS;
}

static double sim_mode_rate(CGDisplayModeRef mode)
{
	Layer *asked_for = sim.main_context;
	return asked_for->hz ? asked_for->hz : sim.reported_hz;
}

static Class sim_class(const char *name)
{
	if (strcmp(name, "NSNotificationCenter") == 0)
		return [Center class];
	return sim.loaded && strcmp(name, "CAMetalLayer") == 0 ? [Layer class] : Nil;
}

static void sim_async(dispatch_queue_t queue, void *context, dispatch_function_t work)
{
	CHECK(sim.main_work == NULL, "asked for the screen twice at once");
	sim.main_work = work;
	sim.main_context = context;
	sim.main_at = sim.now + sim.main_delay;
}

static void refresh_display(void)
{
	for (int i = 0; i < sim.layer_count; i++) {
		Layer *layer = sim.layers[i];
		if (layer->queued == 0 || layer->frames[layer->queue[0]->frame].ready > sim.now)
			continue;
		if (layer->on_screen)
			layer->on_screen->busy = false;
		Drawable *drawable = layer->on_screen = layer->queue[0];
		layer->queued--;
		memmove(layer->queue, layer->queue + 1, sizeof(id) * (size_t)layer->queued);
		layer->frames[drawable->frame].shown = sim.now;
		drawable->shown = between(0, 100) < sim.no_time_percent ? 0 : sim.now + sim.ahead;
		drawable->tell_at = sim.now + between(MS / 5, MS);
	}
	sim.next_refresh += sim.period;
}

// Moves the clock, and does everything that happens on the way in order.
static void run_until(int64_t end)
{
	for (;;) {
		int64_t next = sim.next_refresh;
		Drawable *told = nil;
		for (int i = 0; i < sim.layer_count; i++)
			for (int j = 0; j < DRAWABLES; j++) {
				Drawable *drawable = sim.layers[i]->drawables[j];
				if (drawable->tell_at && drawable->tell_at < next) {
					next = drawable->tell_at;
					told = drawable;
				}
			}
		bool main_next = sim.main_work && sim.main_at < next;
		if (main_next)
			next = sim.main_at;
		if (next > end)
			break;
		sim.now = next;
		if (main_next) {
			dispatch_function_t work = sim.main_work;
			sim.main_work = NULL;
			work(sim.main_context);
		} else if (told) {
			told->tell_at = 0;
			if (told->handler) {
				if (!sim.silent)
					told->handler(told);
				Block_release(told->handler);
				told->handler = nil;
			}
		} else {
			refresh_display();
		}
	}
	sim.now = end;
}

static kern_return_t sim_wait_until(uint64_t target)
{
	int64_t end = (int64_t)((target * sim.timebase.numer + sim.timebase.denom - 1) / sim.timebase.denom);
	int64_t wait = end - sim.now;
	double refreshes = (double)(target - sim_absolute_time()) / (double)interval;
	if (refreshes > sim.longest_wait)
		sim.longest_wait = refreshes;
	// Now and then, a signal ends the wait early.
	if (++sim.waits % 97 == 0 && wait > 2) {
		run_until(sim.now + wait / 2);
		return KERN_ABORTED;
	}
	bool late = sim.late_every && sim.waits % sim.late_every == 0;
	run_until(end + (late ? sim.late_by : between(0, MS / 20)));
	return KERN_SUCCESS;
}

@implementation Drawable
- (void)addPresentedHandler:(void (^)(id))block
{
	handler = Block_copy(block);
}
- (double)presentedTime
{
	return (double)shown / 1e9;
}
@end

static void *draw_on_other_thread(void *layer)
{
	[(Layer *)layer nextDrawable];
	sim.frame_drawn = true;
	return NULL;
}

@implementation Layer
- (CGSize)drawableSize
{
	return CGSizeMake(width, 1000);
}
- (unsigned long)maximumDrawableCount
{
	return (unsigned long)count;
}
- (BOOL)displaySyncEnabled
{
	return sync;
}
- (void)setDisplaySyncEnabled:(BOOL)on
{
	if (sim.draw_during_sync) {
		sim.draw_during_sync = false;
		sim.frame_drawn = false;
		CHECK(pthread_create(&sim.other_thread, NULL, draw_on_other_thread, self) == 0, "no thread");
		// The other thread should have to wait for this one, so only give it
		// some time.
		for (int i = 0; i < 200 && !sim.frame_drawn; i++)
			usleep(1000);
	}
	sync = on;
}
// The real method, which the pacer calls once it has waited.
- (id)nextDrawable
{
	frames[frame_count].begun = sim.now;
	if (objc_getAssociatedObject(self, &game_sync) != nil && !sync)
		sim.could_tear = true;
	for (int64_t start = sim.now; sim.now - start < SECOND; run_until(sim.next_refresh))
		for (int i = 0; i < count; i++)
			if (!drawables[i]->busy) {
				drawables[i]->busy = true;
				return drawables[i];
			}
	return nil;
}
@end

@implementation Center
+ (id)defaultCenter
{
	static Center *center;
	return center ? center : (center = [[Center alloc] init]);
}
- (id)addObserverForName:(id)name object:(id)object queue:(id)queue usingBlock:(void (^)(id))block
{
	if (CFEqual(name, CFSTR("NSWindowDidChangeScreenNotification"))) {
		CHECK(sim.screen_changed == nil, "watched the screens twice");
		sim.screen_changed = Block_copy(block);
	}
	return self;
}
@end

static Layer *new_layer(double width)
{
	Layer *layer = [[Layer alloc] init];
	for (int i = 0; i < DRAWABLES; i++)
		layer->drawables[i] = [[Drawable alloc] init];
	layer->count = DRAWABLES;
	layer->sync = YES;
	layer->width = width;
	layer->frames = calloc(MAX_FRAMES, sizeof(Frame));
	sim.layers[sim.layer_count++] = layer;
	return layer;
}

// A display that says it's hz. No display is exactly the rate it says.
static void set_display(double hz)
{
	sim.reported_hz = hz;
	sim.period = (int64_t)(1e9 / hz * 1.0002);
}

static Layer *start(double hz)
{
	set_display(hz);
	sim.now = 3 * 24 * 3600 * SECOND;
	sim.next_refresh = sim.now + sim.period / 3;
	sim.random = 1;
	sim.main_delay = 2 * MS;
	sim.loaded = true;
	pacer_load();
	return new_layer(1000);
}

// How long a game's frames take, before and after it asks for the drawable.
typedef struct {
	int64_t work_low, work_high, last_low, last_high;
	// Every so many frames, one takes this long instead.
	int spike_every;
	int64_t work_spike, last_spike;
} Game;

// Draws one frame, and leaves the clock where the next one starts.
static void draw(Layer *layer, const Game *game)
{
	int number = layer->frame_count;
	bool spike = game->spike_every && number % game->spike_every == game->spike_every - 1;
	// The game's own setting keeps turning display sync off.
	if (number % 500 == 0 && (number == 0 || !sim.asks_once))
		[layer setDisplaySyncEnabled:NO];
	run_until(sim.now + (spike && game->work_spike ? game->work_spike : between(game->work_low, game->work_high)));
	Frame *frame = &layer->frames[number];
	frame->asked = sim.now;
	Drawable *drawable = [layer nextDrawable];
	if (drawable == nil || number + 1 == MAX_FRAMES) {
		CHECK(false, "frame %d never got a drawable", number);
		exit(1);
	}
	drawable->frame = number;
	int64_t before = number ? layer->frames[number - 1].ready : 0;
	int64_t last = spike && game->last_spike ? game->last_spike : between(game->last_low, game->last_high);
	frame->ready = (sim.now > before ? sim.now : before) + last;
	layer->queue[layer->queued++] = drawable;
	layer->frame_count++;
}

// Plays for a while. Returns the first frame that belongs to it.
static int play(Layer *layer, const Game *game, int64_t length)
{
	int first = layer->frame_count;
	for (int64_t end = sim.now + length; sim.now < end;)
		draw(layer, game);
	return first;
}

typedef struct {
	double fps;		// Frames shown a second.
	double mean, worst;	// From the start of the last step to the screen, in refreshes.
	int longest_queue;	// The most frames in a row that took over 1.5 refreshes.
	int over;		// How many took that long.
	int count;
	int repeats;		// Refreshes that showed the frame before again.
} Result;

// How the frames from first on went. The last few haven't been shown yet.
static Result measure(Layer *layer, int first)
{
	Result result = {0};
	int last = first, run = 0;
	double total = 0;
	for (int i = first; i < layer->frame_count && layer->frames[i].shown; i++) {
		Frame *frame = &layer->frames[i];
		double wait = (double)(frame->shown - frame->begun) / (double)sim.period;
		total += wait;
		result.worst = wait > result.worst ? wait : result.worst;
		run = wait > 1.5 ? run + 1 : 0;
		result.over += wait > 1.5;
		result.longest_queue = run > result.longest_queue ? run : result.longest_queue;
		result.count++;
		if (i > first)
			result.repeats +=
				(int)((frame->shown - layer->frames[last].shown + sim.period / 2) / sim.period) - 1;
		last = i;
	}
	result.fps = (last - first) * 1e9 / (double)(layer->frames[last].shown - layer->frames[first].shown);
	result.mean = total / result.count;
	return result;
}

static double latency(Result r)
{
	return r.mean * (double)sim.period / 1e6;
}

static Result measured(const char *what, Layer *layer, int first)
{
	Result r = measure(layer, first);
	if (getenv("PACER_VERBOSE"))
		printf("    %-22s %6.2f fps, to the screen: mean %.2f, worst %.2f, longest queue %d, lead %.2f ms, "
		       "latency %.2f ms, repeats %d\n",
		       what, r.fps, r.mean, r.worst, r.longest_queue,
		       (double)lead * timebase.numer / timebase.denom / 1e6, latency(r), r.repeats);
	return r;
}

// A game that needs part of each refresh, such as 0.7 of it.
static Game game_at(double hz, double share)
{
	int64_t refresh = (int64_t)(1e9 / hz), work = (int64_t)((double)refresh * share);
	return (Game){work - refresh / 10, work + refresh / 10, refresh / 8, refresh / 5};
}

#define CHECK_FPS(r, least) CHECK((r).fps >= (least), "%.2f fps", (r).fps)
#define CHECK_WORST(r, most) CHECK((r).worst <= (most), "%.2f refreshes", (r).worst)
#define CHECK_MEAN(r, most) CHECK((r).mean <= (most), "%.2f refreshes", (r).mean)
#define CHECK_REPEATS(r, most) CHECK((r).repeats <= (most), "%d repeats", (r).repeats)
// How long frames take to reach the screen on average, in milliseconds.
#define CHECK_LATENCY(r, most) CHECK(latency(r) <= (most), "%.2f ms", latency(r))
#define CHECK_QUEUE(r, most) CHECK((r).longest_queue <= (most), "%d frames", (r).longest_queue)

// ---- The scenarios ----

static void stop_pacing(void)
{
	method_setImplementation(class_getInstanceMethod([Layer class], @selector(nextDrawable)), (IMP)next_drawable);
}

// Without the pacer, the simulated game has the queue that the pacer is for.
static void queues_without_the_pacer(void)
{
	Layer *layer = start(120);
	stop_pacing();
	Game game = game_at(120, 0.7);
	Result r = measured("no pacer", layer, play(layer, &game, 10 * SECOND));
	CHECK(r.mean > 2, "%.2f refreshes", r.mean);
}

static void holds_a_fast_game_to_the_display(void)
{
	double rates[] = {59.94, 60, 120, 144, 240};
	Layer *layer = start(rates[0]);
	for (int i = 0; i < 5; i++) {
		set_display(rates[i]);
		Game game = game_at(rates[i], 0.7);
		// The pacer looks for a new rate every three seconds.
		play(layer, &game, 5 * SECOND);
		Result r = measured("fast", layer, play(layer, &game, 20 * SECOND));
		CHECK_FPS(r, rates[i] * 0.998);
		// The lead is at least 8 ms.
		CHECK_WORST(r, rates[i] < 100 ? 0.8 : 8.1e6 / (double)sim.period);
	}
}

// Not to half the refresh rate, as display sync does with fewer drawables.
static void never_holds_a_slow_game_back(void)
{
	double rates[] = {119, 110, 94, 80, 62, 60, 59, 45, 30};
	Layer *layer = start(120);
	for (int i = 0; i < 9; i++) {
		int64_t work = (int64_t)(1e9 / rates[i]);
		Game game = {work - MS / 2, work + MS / 2, MS, 2 * MS};
		Result r = measured("slow", layer, play(layer, &game, 20 * SECOND));
		CHECK_FPS(r, rates[i] * 0.99);
		CHECK_WORST(r, 1.6);
		CHECK_QUEUE(r, 1);
	}
	// It's held to the display again as soon as it's fast enough.
	Game game = game_at(120, 0.7);
	Result r = measured("fast again", layer, play(layer, &game, 10 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, 2);
	// The burst ends, and the queue with it.
	r = measured("and after", layer, play(layer, &game, 10 * SECOND));
	CHECK_WORST(r, 1);
	CHECK_REPEATS(r, 0);
}

static void recovers_from_slow_frames(void)
{
	Layer *layer = start(120);
	// Every two seconds, the game takes 40 ms to get to a frame's last step.
	// That's five refreshes, and nothing more should be lost.
	Game game = game_at(120, 0.7);
	game.spike_every = 240;
	game.work_spike = 40 * MS;
	Result r = measured("slow work", layer, play(layer, &game, 20 * SECOND));
	CHECK_FPS(r, 120 * (1 - 5.0 / 240));
	// Slow frames come more often than a burst takes to end, so one frame
	// waits for the screen all the time.
	CHECK_WORST(r, 2);
	// Now the GPU takes too long.
	game.work_spike = 0;
	int64_t spikes[] = {14 * MS, 30 * MS};
	for (int i = 0; i < 2; i++) {
		game.last_spike = spikes[i];
		r = measured("slow last step", layer, play(layer, &game, 20 * SECOND));
		CHECK_FPS(r, 120 * (1 - 5.0 / 240));
		CHECK_WORST(r, 5);
		CHECK_MEAN(r, 2);
	}
	// A long wait, such as for a new level.
	Game loading = {5 * SECOND, 5 * SECOND, MS, MS};
	draw(layer, &loading);
	game.last_spike = 0;
	play(layer, &game, SECOND);
	r = measured("after loading", layer, play(layer, &game, 10 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, 1);
	r = measured("and after", layer, play(layer, &game, 10 * SECOND));
	CHECK_WORST(r, 1);
	CHECK_REPEATS(r, 0);
}

static void forgets_late_frames_when_it_loses_the_refreshes(void)
{
	Layer *layer = start(120);
	Game game = game_at(120, 0.7), loading = {5 * SECOND, 5 * SECOND, MS, MS};
	play(layer, &game, 5 * SECOND);
	// Frames queue up behind a slow one, and then the game stops for a while.
	game.last_spike = 30 * MS;
	game.spike_every = 240;
	for (int i = 0; i < 500 && !last_missed; i++)
		draw(layer, &game);
	CHECK(last_missed && burst_until > frame_seq, "no burst");
	game.spike_every = 0;
	// Word of the last frame only comes once the game is drawing again.
	Frame *last = &layer->frames[layer->frame_count - 1];
	while (!last->shown)
		run_until(sim.next_refresh);
	layer->on_screen->tell_at = sim.now + 6 * SECOND;
	run_until(sim.now + MS);
	uint64_t lead_before = lead, generation_before = generation;
	draw(layer, &loading);
	CHECK(generation == generation_before + 1, "%llu generations", generation - generation_before);
	CHECK(burst_until == 0 && !last_missed, "still in a burst");
	int kept = 0;
	for (int i = 0; i < RECENT; i++)
		kept += recent[i].refresh != 0;
	CHECK(kept == 1, "%d frames kept, not just the new one", kept);
	layer->on_screen->tell_at = sim.now + 1;
	run_until(sim.now + 1);
	CHECK(burst_until == 0 && !last_missed && last_refresh == 0, "old word counted");
	CHECK(lead == lead_before, "the lead changed");
	// The refreshes are found again, and lost only once.
	play(layer, &game, SECOND / 10);
	CHECK(last_refresh != 0, "the refreshes are still lost");
	Result r = measured("after a stop", layer, play(layer, &game, 10 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, 1.1);
	CHECK(generation == generation_before + 1, "%llu generations", generation - generation_before);
}

static void learns_when_to_start(void)
{
	// A last step longer than the first lead, half a refresh. Few frames miss
	// once the lead is longer.
	Layer *layer = start(120);
	Game game = game_at(120, 0.7);
	game.last_low = 5 * MS;
	game.last_high = 6 * MS;
	play(layer, &game, 10 * SECOND);
	Result r = measured("long last step", layer, play(layer, &game, 60 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_MEAN(r, 1);
	CHECK(r.over * 20 < r.count, "%d of %d frames were late", r.over, r.count);
	// A short one. Frames start later again, but never less than 8 ms ahead.
	game.last_low = MS / 2;
	game.last_high = MS;
	play(layer, &game, 400 * SECOND);
	r = measured("short last step", layer, play(layer, &game, 20 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_LATENCY(r, 8.1);
	CHECK_REPEATS(r, 0);
}

// Frames that are late one at a time, at two display rates. The first can show
// the frame before it again, but a burst then hides the others.
static void hides_late_frames(void)
{
	const struct {
		double hz, late, usual, burst;
	} displays[] = {{60, 8, 8.5, 17.1}, {120, 5, 8.1, 16.5}};
	Layer *layer = start(60);
	for (int i = 0; i < 2; i++) {
		double hz = displays[i].hz;
		printf("  at %.0f Hz\n", hz);
		set_display(hz);
		Game game = game_at(hz, 0.7);
		play(layer, &game, 10 * SECOND);
		Result r = measured("steady", layer, play(layer, &game, 20 * SECOND));
		CHECK_FPS(r, hz * 0.998);
		CHECK_LATENCY(r, displays[i].usual);
		CHECK_REPEATS(r, 0);
		// Every 240 frames, one gets to its last step late.
		game.spike_every = 240;
		game.work_spike = (int64_t)(1e9 / hz + displays[i].late * MS);
		r = measured("late frames", layer, play(layer, &game, 20 * SECOND));
		CHECK_LATENCY(r, displays[i].burst);
		CHECK_REPEATS(r, 1);
		// Afterwards, the latency goes back down.
		game.spike_every = 0;
		play(layer, &game, 7 * SECOND);
		r = measured("steady again", layer, play(layer, &game, 20 * SECOND));
		CHECK_LATENCY(r, displays[i].usual);
		CHECK_REPEATS(r, 0);
	}
}

// 70 fps at 120 Hz: every frame starts at once, so none waits for longer than
// it takes the next refresh it can make to come.
static void shows_a_slow_games_frames_at_once(void)
{
	Layer *layer = start(120);
	Game game = {(int64_t)(1e9 / 70) - MS, (int64_t)(1e9 / 70) + MS, MS, 2 * MS};
	play(layer, &game, 5 * SECOND);
	int first = play(layer, &game, 20 * SECOND);
	Result r = measured("70 fps", layer, first);
	CHECK_FPS(r, 69.5);
	CHECK_LATENCY(r, 7);
	CHECK_WORST(r, 1.4);
	CHECK_QUEUE(r, 0);
	// 50 of the 120 refreshes a second have no new frame.
	CHECK_REPEATS(r, 1010);
	int held = 0;
	for (int i = first; i < layer->frame_count; i++)
		held += layer->frames[i].begun > layer->frames[i].asked;
	CHECK(held == 0, "%d frames were held back", held);
}

// The system can also end the pacer's own waits late. That can make the lead a
// little longer, but frames are only far ahead of the screen in a burst.
static void copes_with_waits_that_end_late(void)
{
	const struct {
		double hz, usual;
		int repeats;
	} displays[] = {{60, 10.5, 15}, {120, 8.4, 0}};
	Layer *layer = start(60);
	for (int i = 0; i < 2; i++) {
		double hz = displays[i].hz;
		set_display(hz);
		Game game = game_at(hz, 0.5);
		play(layer, &game, 5 * SECOND);
		sim.late_every = (int)(8 * hz);
		sim.late_by = hz < 100 ? 7 * MS : 5 * MS;
		Result r = measured("late waits", layer, play(layer, &game, 200 * SECOND));
		CHECK_FPS(r, hz * 0.998);
		CHECK_LATENCY(r, hz < 100 ? 15.5 : 12);
		CHECK_REPEATS(r, displays[i].repeats);
		sim.late_every = 0;
		play(layer, &game, 7 * SECOND);
		r = measured("after late waits", layer, play(layer, &game, 20 * SECOND));
		CHECK_LATENCY(r, displays[i].usual);
		CHECK_REPEATS(r, 0);
	}
}

static void keeps_going_without_word_from_the_screen(void)
{
	Layer *layer = start(120);
	Game game = game_at(120, 0.7);
	// No frame has a time, then some do, then nothing is said at all.
	sim.no_time_percent = 100;
	Result r = measured("no times", layer, play(layer, &game, 20 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, DRAWABLES);
	sim.no_time_percent = 30;
	play(layer, &game, 3 * SECOND);
	r = measured("some times", layer, play(layer, &game, 20 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, 1.6);
	sim.silent = true;
	r = measured("silent", layer, play(layer, &game, 20 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, DRAWABLES);
	sim.silent = false;
	sim.no_time_percent = 0;
	play(layer, &game, 3 * SECOND);
	r = measured("back", layer, play(layer, &game, 20 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, 1.1);
	// Times can also be a little ahead of the clock.
	sim.ahead = 4 * MS;
	game = game_at(120, 0.5);
	play(layer, &game, 3 * SECOND);
	r = measured("ahead", layer, play(layer, &game, 20 * SECOND));
	CHECK_FPS(r, 119);
	CHECK_WORST(r, 2);
}

static void follows_the_window_to_other_displays(void)
{
	Layer *layer = start(120);
	Game game = game_at(120, 0.7);
	play(layer, &game, 10 * SECOND);
	double rates[] = {60, 120};
	for (int i = 0; i < 2; i++) {
		set_display(rates[i]);
		// Until the pacer has looked, there can be a full queue, but no more.
		Result r = measured("moving", layer, play(layer, &game, 4 * SECOND));
		CHECK_WORST(r, DRAWABLES);
		play(layer, &game, SECOND);
		r = measured("moved", layer, play(layer, &game, 10 * SECOND));
		CHECK_FPS(r, rates[i] * 0.995);
		CHECK_WORST(r, 1);
	}
	// A display with no known rate isn't paced, and the game gets its own
	// display sync setting back.
	sim.reported_hz = 0;
	play(layer, &game, 4 * SECOND);
	CHECK(!layer->sync, "display sync is still on");
	sim.reported_hz = 120;
	play(layer, &game, 5 * SECOND);
	Result r = measured("known again", layer, play(layer, &game, 10 * SECOND));
	CHECK_FPS(r, 119.5);
	CHECK_WORST(r, 1.1);
}

static void notices_a_new_display_at_once(void)
{
	Layer *layer = start(120);
	Game game = game_at(120, 0.7);
	play(layer, &game, 10 * SECOND);
	double rates[] = {60, 120};
	for (int i = 0; i < 2; i++) {
		// The pacer has only just asked, so it won't again for three seconds.
		for (uint64_t asked = screen_asked; screen_asked == asked;)
			draw(layer, &game);
		play(layer, &game, SECOND / 10);
		set_display(rates[i]);
		sim.screen_changed(nil);
		play(layer, &game, SECOND / 20);
		CHECK(logged_hz == rates[i], "still at %.2f Hz", logged_hz);
		play(layer, &game, SECOND);
		Result r = measured("moved", layer, play(layer, &game, SECOND));
		CHECK_FPS(r, rates[i] * 0.995);
		CHECK_WORST(r, 1.1);
	}
}

static void ignores_the_display_of_an_earlier_window(void)
{
	Layer *small = start(120);
	Game game = game_at(120, 0.7);
	play(small, &game, SECOND);
	// The main thread is busy, and a larger window opens before it says that
	// the first one is on another display now.
	sim.main_delay = SECOND / 10;
	small->hz = 60;
	while (!sim.main_work)
		draw(small, &game);
	Layer *large = new_layer(2000);
	for (int i = 0; i < 100; i++) {
		draw(large, &game);
		CHECK(logged_hz == 120, "frame %d is paced at %.2f Hz", i, logged_hz);
	}
	// Its own display still counts.
	large->hz = 60;
	play(large, &game, 4 * SECOND);
	CHECK(logged_hz == 60, "still at %.2f Hz", logged_hz);
}

static void paces_only_the_largest_window(void)
{
	Layer *small = start(120);
	Game game = game_at(120, 0.7), quick = {MS / 10, MS / 5, MS / 10, MS / 5};
	Result r = measured("alone", small, play(small, &game, 5 * SECOND));
	CHECK_FPS(r, 119);
	// A larger window opens, and takes over while the first still draws.
	Layer *large = new_layer(2000);
	for (int i = 0; i < 1000; i++) {
		draw(large, &game);
		draw(small, &quick);
		Frame *frame = &small->frames[small->frame_count - 1];
		CHECK(frame->begun == frame->asked, "the small window waited at frame %d", i);
	}
	CHECK(paced_layer == large, "the large window isn't paced");
	r = measured("large", large, 100);
	CHECK_FPS(r, 119);
	CHECK_WORST(r, 1.6);
	// Once it has closed, the first is paced again.
	run_until(sim.now + 2 * SECOND);
	r = measured("small again", small, play(small, &game, 5 * SECOND));
	CHECK(paced_layer == small, "the small window isn't paced");
	CHECK_FPS(r, 119);
	CHECK_WORST(r, 2);
}

// A GPU that needs about a refresh or longer for each frame, and a game that
// needs little. Frames only come as fast as the GPU can draw them if it always
// has the next one.
static void keeps_a_busy_gpu_busy(void)
{
	const struct {
		double hz, gpu; // How long the GPU takes, in milliseconds.
	} games[] = {{60, 16.5}, {60, 18}, {60, 22}, {50, 18.5}, {50, 21.5}, {50, 26}, {120, 9}};
	enum { GAMES = sizeof(games) / sizeof(games[0]) };
	Result paced[GAMES];
	Layer *layer = start(60);
	for (int i = 0; i < 2 * GAMES; i++) {
		double hz = games[i % GAMES].hz, gpu = games[i % GAMES].gpu;
		if (i == GAMES)
			stop_pacing();
		set_display(hz);
		Game game = {3 * MS, 5 * MS, (int64_t)((gpu - 0.5) * MS), (int64_t)((gpu + 0.5) * MS)};
		play(layer, &game, 10 * SECOND);
		printf("  %.1f ms at %.0f Hz\n", gpu, hz);
		Result r = measured(i < GAMES ? "paced" : "not paced", layer, play(layer, &game, 20 * SECOND));
		if (i < GAMES) {
			paced[i] = r;
			continue;
		}
		CHECK_FPS(paced[i - GAMES], r.fps * 0.985);
		CHECK_LATENCY(paced[i - GAMES], latency(r) - 4);
	}
}

// One drawable is on the screen and one waits for it, so frames can't start
// over a refresh ahead. A burst still ends.
static void paces_with_two_drawables(void)
{
	double rates[] = {60, 120, 240};
	Layer *layer = start(60);
	layer->count = 2;
	for (int i = 0; i < 3; i++) {
		double hz = rates[i], usual = hz < 100 ? 8.5 : hz < 200 ? 8.1 : 4;
		printf("  at %.0f Hz\n", hz);
		set_display(hz);
		Game game = game_at(hz, 0.5);
		play(layer, &game, 5 * SECOND);
		Result r = measured("steady", layer, play(layer, &game, 20 * SECOND));
		CHECK_FPS(r, hz * 0.998);
		CHECK_LATENCY(r, usual);
		game.spike_every = 240;
		game.work_spike = (int64_t)(1.6e9 / hz);
		r = measured("late frames", layer, play(layer, &game, 20 * SECOND));
		CHECK_WORST(r, 1);
		CHECK_REPEATS(r, 20 * (int)hz / 240);
		game.spike_every = 0;
		play(layer, &game, 7 * SECOND);
		r = measured("steady again", layer, play(layer, &game, 20 * SECOND));
		CHECK_LATENCY(r, usual);
		CHECK_REPEATS(r, 0);
	}
}

static int sidebar_limit;
static void sim_probe(int *mode, double *fps, int *a, int *b)
{
	*mode = sidebar_limit;
}

// The game turns display sync off once, before its first frame, and gets that
// back whenever its window isn't paced.
static void gives_display_sync_back(void)
{
	sim.asks_once = true;
	Layer *small = start(120);
	bridgeplay_probe = sim_probe;
	Game game = game_at(120, 0.7), quick = {MS / 10, MS / 5, MS / 10, MS / 5};
	play(small, &game, SECOND);
	CHECK(small->sync, "display sync is off while pacing");
	// The display's rate isn't known for a while.
	sim.reported_hz = 0;
	play(small, &game, 4 * SECOND);
	CHECK(!small->sync, "display sync is still on without a rate");
	sim.reported_hz = 120;
	play(small, &game, 4 * SECOND);
	CHECK(small->sync, "display sync is off once the rate is known");
	// A larger window takes over. Its game changes its mind while it's paced.
	Layer *large = new_layer(2000);
	for (int i = 0; i < 100; i++) {
		draw(large, &game);
		draw(small, &quick);
	}
	CHECK(paced_layer == large && large->sync, "display sync is off for the new window");
	CHECK(!small->sync, "display sync is still on for the old window");
	[large setDisplaySyncEnabled:YES];
	// The first is paced again once the larger one stops drawing.
	run_until(sim.now + 2 * SECOND);
	play(small, &game, SECOND);
	CHECK(paced_layer == small && small->sync, "display sync is off for the first window");
	// Bridgeplay's own limit, from its sidebar, ends the pacing for good.
	for (sidebar_limit = 1; sidebar_limit >= 0; sidebar_limit--) {
		draw(small, &game);
		draw(large, &game);
		CHECK(!small->sync, "display sync is still on with a limit of %d", sidebar_limit);
		CHECK(large->sync, "display sync is off with a limit of %d", sidebar_limit);
	}
	[small setDisplaySyncEnabled:YES];
	CHECK(small->sync, "the game can't turn display sync on");
}

// The game turns display sync off while another thread draws a frame.
static void turn_sync_off_while_drawing(Layer *layer)
{
	sim.draw_during_sync = true;
	[layer setDisplaySyncEnabled:NO];
	pthread_join(sim.other_thread, NULL);
}

// The game's setting and the pacer's can come from two threads at once. The
// pacer's always has the last word.
static void sets_display_sync_from_two_threads(void)
{
	sim.asks_once = true;
	Layer *layer = start(120);
	bridgeplay_probe = sim_probe;
	Game game = game_at(120, 0.7);
	// The display's rate is known after the first frame, so the next is paced.
	draw(layer, &game);
	run_until(sim.main_at);
	CHECK(display_hz == 120 && !layer->sync, "already paced");
	turn_sync_off_while_drawing(layer);
	CHECK(layer->sync, "display sync is off while pacing");
	// Now that frame is the one that ends the pacing.
	sidebar_limit = 1;
	turn_sync_off_while_drawing(layer);
	CHECK(!layer->sync, "display sync is still on after pacing");
}

static const struct {
	const char *name;
	void (*run)(void);
} scenarios[] = {
	{"queues without the pacer", queues_without_the_pacer},
	{"holds a fast game to the display", holds_a_fast_game_to_the_display},
	{"never holds a slow game back", never_holds_a_slow_game_back},
	{"recovers from slow frames", recovers_from_slow_frames},
	{"forgets late frames when it loses the refreshes", forgets_late_frames_when_it_loses_the_refreshes},
	{"learns when to start", learns_when_to_start},
	{"hides late frames", hides_late_frames},
	{"shows a slow game's frames at once", shows_a_slow_games_frames_at_once},
	{"copes with waits that end late", copes_with_waits_that_end_late},
	{"keeps going without word from the screen", keeps_going_without_word_from_the_screen},
	{"follows the window to other displays", follows_the_window_to_other_displays},
	{"notices a new display at once", notices_a_new_display_at_once},
	{"ignores the display of an earlier window", ignores_the_display_of_an_earlier_window},
	{"paces only the largest window", paces_only_the_largest_window},
	{"keeps a busy GPU busy", keeps_a_busy_gpu_busy},
	{"paces with two drawables", paces_with_two_drawables},
	{"gives display sync back", gives_display_sync_back},
	{"sets display sync from two threads", sets_display_sync_from_two_threads},
};

int main(void)
{
	// How long a tick is for Intel programs, such as the game, and for Apple
	// Silicon ones.
	const mach_timebase_info_data_t timebases[] = {{1, 1}, {125, 3}};
	int failures = 0;
	for (size_t i = 0; i < 2 * sizeof(scenarios) / sizeof(scenarios[0]); i++) {
		sim.timebase = timebases[i % 2];
		printf("%s (ticks of %u/%u ns)\n", scenarios[i / 2].name, sim.timebase.numer, sim.timebase.denom);
		fflush(stdout);
		pid_t child = fork();
		if (child == 0) {
			alarm(20);
			scenarios[i / 2].run();
			CHECK(sim.longest_wait <= 2.6, "a frame was held for %.2f refreshes", sim.longest_wait);
			CHECK(!sim.could_tear, "display sync was off while pacing");
			exit(failed);
		}
		int status = 0;
		if (child < 0 || waitpid(child, &status, 0) != child || status != 0) {
			if (WIFSIGNALED(status))
				printf("    stopped by signal %d (%s)\n", WTERMSIG(status), strsignal(WTERMSIG(status)));
			printf("    FAILED\n");
			failures++;
		}
	}
	return failures != 0;
}
