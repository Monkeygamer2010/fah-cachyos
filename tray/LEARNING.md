# Learning Rust with fah-tray

This walks through the tray's code in the order that makes it easiest to
follow, and explains each Rust idea the first time it appears. Every idea
links to the matching chapter of *The Rust Programming Language* ("the Rust
Book", free at https://doc.rust-lang.org/book/).

Keep the source file open next to this page while you read.

## Before you start

The Rust project is the `fah-tray/` folder next to this file, and every
path below (`src/main.rs`, …) is inside it. Run cargo there:

```bash
cd fah-tray
```

```bash
cargo build      # compile (the result is target/debug/fah-tray)
cargo test       # compile and run the tests
cargo run        # compile and start the tray
```

(While the installed tray runs, `cargo run` waits 20 seconds, says "fah-tray
is already running" and ends: choose **Close tray only** in its menu first.)

Cargo is Rust's build tool and package manager: [Hello,
Cargo!](https://doc.rust-lang.org/book/ch01-03-hello-cargo.html).
`Cargo.toml` lists the libraries ("crates") the program uses. Each has a
comment saying why. `Cargo.lock` records their exact versions, so every build
uses the same code.

The design in one picture (also at the top of `main.rs`):

```text
  client.rs  (WebSocket) --+
  gpu.rs     (GPU monitor) +--> Event channel --> main loop (app.rs) --> icon.rs --> tray.rs
  tray.rs    (menu clicks) +                         |  |
  desktop.rs (systemctl)   +                         |  +--> Command channel --> client.rs
  editor.rs  (schedules)   +                         |  |
  settings_window.rs       +                         |  +--> fan channel (ToFans) --> fans/worker.rs
  fans/worker.rs (fans)   -+                         |  +--> state file --> settings_window.rs
                                                     +-----> GPU control (on/off) --> gpu.rs
```

The schedules add a few files without threads of their own: `schedule.rs`
reads the file, `timetable.rs` and `scheduler.rs` decide, and `app.rs` acts
once a second. While you are logged out, `runner.rs` does the same job
once a minute, as a separate run of the same program
(`fah-tray --run-schedule`). The fans have a thread of their own
(`fans/worker.rs`, section 23), so a slow fan app never holds up the menu.

Several parts run at the same time on their own **threads**. They do not
change each other's data; they send messages through **channels** to one main
loop. That loop owns nearly all the state and is the only place that changes
it (the fan thread keeps its own). Keep this picture in mind; every file is
one box in it.

## 1. `src/main.rs`: wiring it together

**Modules.** `mod app;` and the lines after it tell Rust that the program is
made of the files `app.rs`, `autopause.rs` and so on. Inside a file, items
marked `pub` can be used from other files, e.g. `crate::state::Status`.
[Modules](https://doc.rust-lang.org/book/ch07-02-defining-modules-to-control-scope-and-privacy.html)

**Variables.** `let mut app = App::new(...)` creates a variable. Variables
cannot change unless declared `let mut`.
[Variables and
Mutability](https://doc.rust-lang.org/book/ch03-01-variables-and-mutability.html)

**Tuples.** `let (config, config_problem) = config::load(...);` takes apart a
*tuple*: `load()` returns two values at once, the settings and what was
wrong with the file (if anything), and this line names both.
[The Tuple Type](https://doc.rust-lang.org/book/ch03-02-data-types.html#the-tuple-type)

**Channels.** `mpsc::channel::<Event>()` returns a pair: a `Sender` and a
`Receiver`. Whatever is sent into the sender comes out of the receiver, in
order, even across threads. "mpsc" means *multiple producer, single
consumer*: `event_sender.clone()` makes more senders for the other threads,
but there is only one receiver, the main loop.
[Message passing](https://doc.rust-lang.org/book/ch16-02-message-passing.html),
especially [multiple
producers](https://doc.rust-lang.org/book/ch16-02-message-passing.html#creating-multiple-producers-by-cloning-the-transmitter).

**Threads and `move`.** `thread::spawn(move || client::run(sender,
command_receiver))` starts a new thread running that function. `|| ...` is a
closure (a small unnamed function), and `move` makes the closure take
**ownership** of `sender` and `command_receiver`. After this line, `main`
can no longer use them. They belong to the new thread.
[Threads](https://doc.rust-lang.org/book/ch16-01-threads.html),
[Closures](https://doc.rust-lang.org/book/ch13-01-closures.html)

**Ownership** is Rust's central idea: every value has exactly one owner, and
the value is cleaned up when its owner goes away. Passing a value to a
function or closure *moves* it there unless you pass a reference (`&value`).
That rule is what makes sharing data between threads safe: a thread either
owns its data or receives it through a channel.
[What is Ownership?](https://doc.rust-lang.org/book/ch04-01-what-is-ownership.html)

**`let ... else`.** `let Some(_lock) = single_instance_lock(...) else { ...;
return; };` means: if the function returned `Some(value)`, call the value
`_lock` and go on; otherwise run the `else` block, which must leave the
function. [if let and
let...else](https://doc.rust-lang.org/book/ch06-03-if-let.html)

**`match` on a `Result`.** `event_receiver.recv_timeout(...)` returns
`Ok(event)` or one of two kinds of `Err`. The `match` handles all of them,
and Rust refuses to compile if one is forgotten.
[match](https://doc.rust-lang.org/book/ch06-02-match.html)

**The main loop.** `event_receiver.recv_timeout(Duration::from_secs(1))`
waits for the next event, but at most one second. The `match` turns its
three possible results into an event: a real one, `Event::Tick` when the
second ran out with nothing happening (so time-based checks still run, see
section 11), or leaving the loop if the channel closed (it never does here,
because `app` keeps a sender). Each event goes to `app.handle(event)`, and
the new `view` goes to the icon's thread with `icon.show(view)`, but only if
it differs from the one shown (`shown`), so Plasma is not asked to redraw for
nothing. Nothing in this loop may wait for long, because everything else
hears of changes through it: if one event ever takes more than 2 seconds,
that goes to the debug log.

`single_instance_lock` shows **`Option`**: a function that may have nothing
to return gives `Option<T>`, either `Some(value)` or `None`. Its `loop` tries
again every 100 ms until it gets the lock or 20 seconds have passed. An
`Instant` is a moment on a clock that only goes forward, so waiting works
also when somebody sets the computer's clock.

## 2. `src/event.rs`: the messages

**Enums with data.** `Event` is an enum: a value that is exactly one of
several variants. Unlike enums in many languages, variants can carry data:
`ClientMessage(serde_json::Value)` carries a JSON value, and `ServiceDone {
action, success }` carries two named fields. Enums plus `match` are how this
program models "one of these things happened".
[Defining an Enum](https://doc.rust-lang.org/book/ch06-01-defining-an-enum.html)

**`impl` blocks and methods.** `impl ServiceAction { pub fn as_str(self) ...
}` adds a method, called as `action.as_str()`.
[Methods](https://doc.rust-lang.org/book/ch05-03-method-syntax.html)

**`#[derive(...)]`** asks the compiler to write standard code for a type:
`Debug` (printable with `{:?}`), `Clone`, `Copy` (copied instead of moved,
fine for small values), `PartialEq` (comparable with `==`). Derive is
written with a macro, but you only need to know what each name gives you.

**`Copy` or only `Clone`.** `ServiceAction` is `Copy`: it holds nothing but
its variant, so copying it is free and automatic. `MenuAction` is only
`Clone`: some of its variants carry a settings `Change`, which can hold a
`String` (a program name), and a `String` owns memory, so copying it must
be asked for with `.clone()`. Rust never copies something that owns memory
behind your back.

## 3. `src/client.rs`: talking to the Folding@home client

Read the comment at the top first: it says what the client expects.

**Constants.** `const RETRY_DELAY: Duration = ...;` is a named value fixed at
compile time. Every magic number in this program is a constant with a
comment saying why it has that value.

**Structs.** `Command { state, group }` groups related values.
`Option<String>` for `group` says "a group name, or none" without a special
value like an empty string. [Structs](https://doc.rust-lang.org/book/ch05-01-defining-structs.html)

**`Result` and `?`.** Look at `connect()`. It returns `Result<WebSocket<…>,
String>`: either `Ok(socket)` or `Err(message)`. Inside it:

```rust
let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
    .map_err(|e| e.to_string())?;
```

`connect_timeout` returns a `Result` with its own error type. `.map_err(...)`
turns that error into a `String`, and the `?` at the end means: if this is an
`Err`, return it from `connect()` right now; if it is `Ok`, take out the
value and continue. With `?` the "happy path" reads top to bottom.
[Recoverable Errors with
Result](https://doc.rust-lang.org/book/ch09-02-recoverable-errors-with-result.html),
especially [the `?`
operator](https://doc.rust-lang.org/book/ch09-02-recoverable-errors-with-result.html#a-shortcut-for-propagating-errors-the--operator).

**Loops.** `run()` is a `loop` (forever) that connects, talks, and waits
`RETRY_DELAY` before trying again. That is all "reconnect automatically"
takes. `return` leaves it only when the main loop is gone, which shows up as
an error when sending on the channel.

**An enum as a return value.** `talk()` returns `Ended`, which says *why*
the connection ended: `MainLoopGone`, `ClientWentAway` (normal, for example
when the client is restarted) or `Error(reason)`. `run()` matches on it and
prints only real errors. `ended_by()` sorts tungstenite's many error kinds
into those cases. An enum makes every possible outcome visible in one place,
and the compiler checks that `run()` handles all of them.

**Not blocking forever.** In `talk()`, one thread must both receive messages
and send commands. `socket.read()` would normally wait until a message
arrives, so `connect()` sets a 200 ms read timeout. Each pass through the
loop sends every queued command (`commands.try_recv()` never waits), then
waits at most 200 ms for a message. A timeout arrives as an `Err` with kind
`WouldBlock` or `TimedOut` (or `Interrupted`, when the laptop wakes from
sleep), which the `match` treats as "nothing yet". This
is how to do two things on one thread without `async`.

**Match guards.** `Err(tungstenite::Error::Io(error)) if matches!(...) =>`
matches only when the `if` also holds.
[Match guards](https://doc.rust-lang.org/book/ch19-03-pattern-syntax.html#adding-conditionals-with-match-guards)

**References.** `talk(socket, &events, &commands, &mut last_sent)`
passes *references*: `&x` lets the function read `x`, and `&mut x` lets it
change `x`, without taking ownership. The caller keeps the values. Here
`run()` owns `last_sent` (when the last command of each kind was sent) and
lends it to each connection in turn, so the 1.1 s gap between commands of one
kind holds even across reconnections. Rust allows either many `&` references or one `&mut`
at a time, so two parts of the code can never change the same thing at
once.
[References and
Borrowing](https://doc.rust-lang.org/book/ch04-02-references-and-borrowing.html)

## 4. `src/state.rs`: understanding the client's messages

**`serde_json::Value`** is itself an enum: `Null`, `Bool`, `Number`,
`String`, `Array` or `Object`. `apply()` matches on it: an object is a whole
new state, an array is one change, anything else (the `"ping"`) is ignored.

**Taking ownership on purpose.** `apply(&mut self, message: Value)` takes the
message by value (no `&`). The message is stored, or taken apart, and never
needed again by the caller, so moving it avoids copying it.

**Walking with a `&mut`.** `apply_change` follows a path like `["units", 0,
"ppd"]` into the JSON, moving a mutable reference one level deeper per step
(`parent = child`). `child_mut<'a>` has a **lifetime** `'a`: it promises that
the reference it returns points into `parent`, so it stays valid as long as
`parent` does. You rarely need to write lifetimes; in most functions Rust
works them out.
[Lifetimes](https://doc.rust-lang.org/book/ch10-03-lifetime-syntax.html)

**Matching on two values at once.** `match (parent, key) { (Value::Object(map),
Value::String(name)) => ... }` handles "object and text key" and "list and
number key" in one `match`. [Patterns and
Matching](https://doc.rust-lang.org/book/ch19-00-patterns.html)

**`Vec` and `String`.** `Vec<Group>` is a growable list, `String` owned text.
`&str` (as in `fn text(value: &Value) -> String`) is borrowed text.
[Vectors](https://doc.rust-lang.org/book/ch08-01-vectors.html),
[Strings](https://doc.rust-lang.org/book/ch08-02-strings.html)

**Iterators.** `units.iter().filter(|u| u.active).map(|u| u.ppd).sum()` reads
as: go over the units, keep the active ones, take each one's PPD, add them
up. `.any(...)` and `.all(...)` answer yes/no questions about a list.
[Iterators](https://doc.rust-lang.org/book/ch13-02-iterators.html)

**Tests.** The `#[cfg(test)] mod tests` block at the bottom is only compiled
for `cargo test`. Each `#[test]` function is one test, and `assert_eq!(a, b)`
fails it if `a != b`. `include_str!` puts the file
`testdata/fah-client-8.5.6.json`, a recording of a real client, into the
test program, so the tests replay real messages.
[Writing Tests](https://doc.rust-lang.org/book/ch11-01-writing-tests.html)

**`src/waits.rs`: what the client does not say.** The summary also carries
`waits`, tooltip lines for times the client waits silently (a GPU it
cannot use, a dump waiting for its core, a request it keeps retrying). Each
rule in that file names the place in the client's source it mirrors. The
client writes times as text ("2026-12-09T21:26:38Z"), and whether a wait
is over depends on the clock, so `summary_at(now)` takes the time as an
argument and `summary()` passes the real one: the tests use the times the
recordings were made at. The test data, `testdata/fah-client-8.5.6-waits.json`,
holds real states of the client at those moments.

## 5. `src/gpu.rs`: asking the NVIDIA driver

**The boundary.** The tray reads the GPU with one function,
`gpu_processes()`, which returns a plain `Vec<GpuProcess>`. Everything that
*decides* something (autopause.rs) only ever sees such lists, so it can be
tested without a GPU. Keeping "talk to the outside world" separate from
"decide" is the most useful design habit in this program.

**A helper process.** All calls to NVIDIA's library are in `read_here`, and
that never runs in the tray. `gpu_processes()` starts the tray's own program
again (`/proc/self/exe`, which still works after an update replaced the file
on disk) with the hidden argument `--read-gpu`. main.rs sees that argument
first, names the process `fah-tray-gpu` (Linux would show it as "exe") and
calls `helper_main()`, which reads the GPU once, prints the answer as one
line of JSON and exits. Why the detour: a library can forget to give
something back (NVIDIA's left open files behind with driver 620.85.02),
and in a program that runs for days that adds up until nothing can be
opened. A process that exits gives *everything* back. The helper runs
through the fan code's `RealCommands` (section 23) with a 10-second limit, so
a helper that hangs is stopped, and any trouble (it would not start, crashed,
took too long, printed no answer) becomes an `Err` with a short reason, like
any other failed reading. The answer is a plain `Result`: serde writes it as
`{"Ok":[...]}` or `{"Err":"..."}`, and reads it back the same way.

**HashMap.** `busy: HashMap<u32, u32>` maps a process id to its busiest
reading. `busy.entry(pid).or_insert(0)` gets the entry, creating it with 0 if
it is missing, and `*entry = ...` changes the value it points to (`*` follows
a reference). [Hash Maps](https://doc.rust-lang.org/book/ch08-03-hash-maps.html)

**Errors as values.** `Err(NvmlError::NotFound) => {}` treats one specific
error as "no samples, which is fine". `unwrap_or_default()` means "use an
empty list if this failed".

**Testable side effects.** `nvidia_gpus_asleep(devices_dir: &Path)` takes the
directory to look in as an argument instead of always reading `/sys`. The
tests build a fake `/sys` in a temporary directory and pass that.

**Why the GPU must be left alone.** A laptop's NVIDIA GPU switches itself off
when nothing uses it, and then uses almost no power. Any program that talks
to it wakes it up again, and asking NVML "how busy are you?" counts as
talking to it. A tray that asked every 2 seconds, all day, would keep the GPU
awake and drain the battery without anyone noticing. So the tray asks as
little as possible:

1. Only when the answer can change what auto-pause does. That rule is the
   small function `should_read_gpu` in autopause.rs (section 6).
2. Before every NVML call, it reads the GPU's power state from `/sys`, which
   does *not* wake it. If the GPU is asleep, it skips NVML altogether, and
   does not even start the helper (which checks again before it asks).

**Switching a thread on and off with a channel.** `monitor()` runs on its own
thread for the whole program, but it only reads the GPU while the main loop
wants it to. The main loop sends `true` or `false` down a second channel,
`control`. `control.recv_timeout(POLL_INTERVAL)` waits for such a message *or*
for 2 seconds to pass, whichever comes first. A message changes `reading`; a
timeout means "time for the next reading". `Err(RecvTimeoutError::Disconnected)`
means the main loop has gone, so the thread ends. One `match` on the result
covers all three cases. [Message
passing](https://doc.rust-lang.org/book/ch16-02-message-passing.html)

**Functions as arguments.** `monitor(events, control, read)` does not call
`gpu_processes` itself: the function that reads the GPU is passed in as
`read`, a value of type `fn() -> Result<...>`. The tray passes
`gpu_processes`; the tests pass fake ones, so they never touch the real
GPU.

**Panics.** When Rust code hits a bug it cannot handle, it *panics*: the
thread stops. Here that would end the GPU monitor for good, and a pause of
ours would never end. `std::panic::catch_unwind(read)` runs `read` and turns
a panic into an `Err`, so the thread carries on. This is not for ordinary
errors (those are `Result`s); it is a safety net around a reading that went
wrong in a way nobody thought of. (NVIDIA's library itself now runs in the
helper, where a crash only ends the helper.)
[Unrecoverable Errors with
panic!](https://doc.rust-lang.org/book/ch09-01-unrecoverable-errors-with-panic.html)

## 6. `src/autopause.rs`: the rules

Read the comment at the top, then the tests at the bottom. The tests tell the
story ("a game pauses after ten seconds and resumes thirty seconds after it
ends") better than the code does.

**State in a struct, behaviour in methods.** `AutoPause` remembers things
between readings (since when each program has been busy, whether we made the
current pause). `update(&mut self, ...)` takes `&mut self` because it changes
that memory. `culprits(&self)` only reads, so it takes `&self`.

**Time as an argument.** `update` gets `now: Instant` from its caller instead
of reading the clock itself. Tests can pretend 300 seconds have passed by
passing `start + Duration::from_secs(300)`, with no waiting.

**`retain` and `entry`.** `self.above_since.retain(|name, _| names.contains(name))`
keeps only the entries for which the closure returns `true`.

**`*self.free_since.get_or_insert(now)`** sets `free_since` to `now` only if
it was `None`, and returns the value either way.

**A rule as a plain function.** `should_read_gpu(summary, holding_our_pause)`
decides whether NVML may be asked right now. It only looks at its two
arguments and returns `true` or `false`, so every case has its own short test
("leave the GPU alone when the user paused", "...when folding on the CPU
only", ...). `Option<&Summary>` means "a summary, or `None` while the client is
not connected", and the `match` handles both.

**Readings with gaps.** Because the GPU is not always read, `AutoPause` also
gets told about the client separately (`client_changed`), for example when
you press Fold while nobody looks at the GPU. And `forget_readings` throws
away busy-since times once readings stop, so old readings can never trigger
a pause later.

**A short memory.** `recent` keeps the programs above the threshold in each
reading of the last 10 seconds: every update pushes the new reading and
`retain` drops the old ones. `keeps_pause` counts in how many of them a
program was busy. That is the whole "steady use" rule, and the comment above
`keeps_pause` explains why it is fair.

**An enum for the tooltip.** `holding()` returns `Option<Holding>`: `None`
when there is no pause of ours, otherwise one of `InUse(programs)`,
`ResumingIn(seconds)` or `Waiting`. app.rs turns each into a line of text.
Keeping the *decision* here and the *wording* in app.rs means the tests of
each can be short.

**Notes for the debug log.** `AutoPause` does not write files. It pushes
sentences onto `notes`, and app.rs collects them with `take_notes()`, which
uses `std::mem::take` (see section 11) to hand over the list and leave an
empty one behind.

## 7. `src/config.rs`: the settings file

**Traits.** `impl Default for Config` implements the standard `Default` trait,
which promises a `default()` function. A trait is a set of functions a type
promises to have, like an interface. [Traits](https://doc.rust-lang.org/book/ch10-02-traits.html)

**serde.** `#[derive(Deserialize)]` lets the `toml` crate fill a `Config`
from the file's text. `#[serde(default)]` uses `Config::default()` for missing
settings.

**Building a file as text.** The file's text is not written out by hand:
`settings::file_text` builds it from the settings and their descriptions
(section 8). `save()` writes it to a temporary file first and then renames
that over the real file, like the pause file (section 9).

**A struct of paths.** `Paths` holds where every file goes (settings file,
state directory, autostart file), each an `Option<PathBuf>` because HOME
might not be set. `Paths::for_this_user()` finds the real places; the tests
build a `Paths` pointing into a temporary directory, so they never touch
your own files.

**Never failing.** `load()` returns a `Config` and an `Option<String>`, not a
`Result`. On a problem the defaults are used, because a tray icon that
refuses to start over a typo is worse than one that starts with defaults.
The `Option` carries a one-line description of the mistake
(`short_problem`) for the tooltip.

**Testable without changing the environment.** `base_dir` reads
environment variables such as `$XDG_CONFIG_HOME`; `choose_dir` does the
deciding and gets the values as arguments. Its test can then try every case
(set, empty, a relative path, not set) without changing the real
environment, which other tests running at the same time also read. In it,
`Some(dir) if Path::new(&dir).is_absolute() => ...` uses the variable only
if it holds an absolute path; the `_` arm covers everything else.

## 8. `src/settings.rs`: one place for every setting

The settings window, the comments in the settings file and the README all
describe the same settings. If each had its own copy of the words, they
would soon disagree. So each setting's name, one-sentence description,
choices and allowed range live here, once.

**Enums with methods.** `Number` (GPU threshold, Pause after, Resume after)
and `Switch` (the on/off settings) are enums without data. Their methods
answer questions with a `match`: `number.name()`, `number.description()`,
`number.range()`. Adding a setting means adding a variant, and the compiler
then points at every `match` that must handle it.

**Getting and setting a field by name.** `number.get(&config)` and
`number.set(&mut config, value)` pick the right field of `Config`, so the
window code can treat all three numbers the same way.

**Checking input.** `Number::check` and `check_program_name` take what
someone typed and return `Result<value, String>`: the value, or a sentence
saying what is wrong, which the settings window shows under the field. `text.trim().parse::<u64>()`
turns text into a number (or fails), and `(min..=max).contains(&value)`
checks the range. `..=` makes a range that includes its last number.

**`Change`.** One enum describes every change the user can ask for
(`Change::Number(Number::Threshold, 12)`, `Change::AddIgnored(name)`, …).
The settings window only *describes* a change and sends it to the main
loop; app.rs decides what it means. That is the same split as everywhere
else in this program. `apply` makes a change to a `Config` (a plain
function, so a test can use it without the rest of the program).

**An enum with a default.** `BootStart` (`Unknown`, `On`, `Off`,
`Unavailable(reason)`) says whether the client starts at boot.
`#[derive(Default)]` with `#[default]` on `Unknown` makes `Unknown` the
value `BootStart::default()` gives, so `SettingsView::default()` still
works. `BootStart::from_systemctl` turns the one word that
`systemctl is-enabled` prints into it with a `match` on text (`match
output.trim() { "enabled" => ..., "disabled" | "enabled-runtime" => ...,
other => ... }`); `|` means "or", and `other` catches every other word and
names it.

**A test that reads the README.** In `settings_window.rs`,
`include_str!("../../README.md")` puts the README into the test program,
and the test checks that every description the window shows appears in it
word for word, so the documentation cannot fall behind.

## 9. `src/pause_file.rs`: remembering a pause

When the tray restarts, everything in memory is gone. This file is how
auto-pause remembers a pause it made: `~/.local/state/fah-tray/pause.json`.

**serde both ways.** `#[derive(Serialize, Deserialize)]` lets `serde_json`
turn a `SavedPause` into JSON text (`to_string_pretty`) and back
(`from_str`). The structs *are* the file format; there is no parsing code to
write. Nested structs (`SavedGroup` inside `SavedPause`) become nested JSON.

**Writing safely.** `save` writes a temporary file and then renames it over
the real one. A rename is all-or-nothing, so a crash halfway leaves either
the old file or the new one, never half of one.

**Errors you expect.** `delete` treats "the file is not there" as success:
`Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error)` passes
on every other error, and `_ => Ok(())` covers the rest.

## 10. `src/debuglog.rs`: an optional log

**Appending to a file.** `OpenOptions::new().create(true).append(true)`
opens the log for adding lines at the end, creating it if needed.
`writeln!(file, ...)` works like `println!` but writes to the file. The
file is opened for each line and closed again (when `file` goes out of
scope), so nothing stays open.

**Dates without a crate.** The standard library has no calendar. `utc_time`
turns seconds since 1970 into a date with whole-number arithmetic.
`div_euclid` is division that rounds down even for negative numbers, which
the formula needs. Its test checks a leap day and the year 2099.

**Ignoring errors on purpose.** `let _ = fs::rename(...)` throws a `Result`
away. Normally Rust warns about that; `let _ =` says "I know, and I do not
care": a log must never get in the tray's way.

## 11. `src/app.rs`: what to do with each event

`App::handle_at` is one big `match` over `Event`. Each arm is short and calls
a method for the details. Read `on_gpu` (ask auto-pause, then act),
`pause_for` and `resume`, then `on_menu`.

**Time as an argument, again.** `handle(event)` only calls
`handle_at(event, Instant::now())`. The tests call `handle_at` with made-up
times, so "ten seconds later" takes no time at all.

**An enum for "not yet".** `GpuMonitor` has three states: `NoNvidiaGpu`,
`NotStarted` and `Running(sender)`. Only `Running` carries the channel to
the monitor thread, so code that wants to talk to the monitor must first
check that it runs: `let GpuMonitor::Running(control) = &self.gpu else {
return; }`. `start_gpu_monitor` moves from `NotStarted` to `Running`, which
happens at start-up if auto-pause is on, or later when you turn it on in the
settings window.

**Applying a settings change.** `change_setting` makes a changed copy of the
config, and `use_config` swaps it in with `std::mem::replace`, which puts
the new value in a field and hands back the old one. Comparing old and new
then says exactly what changed: auto-pause switched off (give back its pause
with `resume`), switched on (create an `AutoPause`, start the monitor), new
numbers (`AutoPause::set_settings`, which keeps a pause in progress), or the
debug log switched. Finally `save_config` rewrites the file.

**Noticing a hand edit.** `reload_config_if_edited` runs before every event:
it asks the file system when the settings file last changed, how big it
is and which inode it has (`file_stamp`), and reads the file again only
when that differs from what the tray last read or wrote. So a change saved
in a text editor is used within a second, and the next change from the
settings window is made to the new settings, not to old ones.

**`if let` with a condition.** `if let Some((note, at)) = &self.note &&
self.now.duration_since(*at) < NOTE_TIME { ... }` matches *and* checks a
condition in one `if`; both must hold. (These "let chains" need Rust's 2024
edition, which this project uses.)

**Function pointers.** The field `notify: fn(&str, &str, &str)` holds a
*function*. Normally it is `desktop::notify`; the tests store a function that
does nothing, so running the tests does not pop up notifications.
[Function pointers](https://doc.rust-lang.org/book/ch20-04-advanced-functions-and-closures.html#function-pointers)

**Tests that record what happened.** A function pointer such as `notify` or
`open_window` cannot remember anything itself. Where a test wants to know
what was shown, its version pushes into a `thread_local!` list instead: a
variable that each test thread has its own copy of, so tests running at the
same time do not see each other's notifications.

The same goes for every other field that reaches outside the program:
systemd (`read_boot`, `change_boot`, `read_logged_out`,
`switch_logged_out`, `run_service`), the schedule lock, the browser
(`open_url`), the GPU (`read_gpu`), the questions (`confirm`,
`ask_missed`) and the settings window (`open_window`). The tests never call
`App::new` themselves: they call `test_app`, which swaps *all* of them at
once, so no test can forget one. (One did, once: on computers without
the tray installed it failed now and then, whenever the real systemd's
answer arrived before the event the test was waiting for.)

**`std::mem::take`** moves a value out of a field and leaves an empty one
behind. `resume` uses it to take the list of paused groups.

**After every event.** `handle_at` ends with the same few calls, whatever the
event was:
- `check_resume` makes sure the client folds after our Fold, and sends it
  again if not (`Resuming` counts the tries);
- `let_go_if_auto_pause_did` forgets our groups once auto-pause has let go;
- `update_pause_file` builds what the pause file *should* hold and compares
  it with what it holds (`==` works because the structs derive
  `PartialEq`); only a difference is written or deleted;
- `switch_gpu_readings` asks `should_read_gpu` (never while auto-pause is
  off) and tells the GPU monitor when the answer changes. It also forgets
  the old readings then: after a gap they are out of date;
- `check_boot_start_now_and_then` (below);
- `check_schedules` (below).

Doing these after *every* event, instead of in each place that might need
them, means none can be forgotten.

**`retain_mut`.** `follow_our_groups` goes through the groups we paused and
decides for each whether to keep it, and may change it on the way
(`ours.seen_paused = true`). `retain` only lets the closure look; `retain_mut`
lets it change the item too.

**A file as a signal.** While the battery check (the Python script in
`extras/`, see below) has stopped the client because of the battery, it
leaves the file `/run/fah-tray/stopped-on-battery`. `view()` checks it with
`Path::exists()` and changes the tooltip. The file name is a field
(`battery_marker`), so the test can use a temporary file instead.

**Asking now and then.** `check_boot_start_now_and_then` asks systemd
whether the client starts at boot at start-up and then once a minute.
`boot_checked_at: Option<Instant>` is `None` until the first time, so one
`match` covers both "never asked" and "asked long enough ago". The answer
does not come back from the function: a thread sends it later as
`Event::BootStart`, and `handle_at` stores it like any other event.

**Schedules, once a second.** `check_schedules` first needs the schedule
lock (section 21): while a timer run holds it for a moment, the tray simply
tries again at the next event. Then, at most once a second (or at once
after an edit), it calls `scheduler::check` and hands the result to
`carry_out`, which sends the commands and notifications. `scheduled` is
where auto-pause and the schedules meet: while auto-pause holds a pause, a
window's start does not fold (auto-pause folds when the game is done), and
a Finish waits for that resume. The tests set the time with `test_time`
and a UTC zone, so "Monday 18:00" is just a number there, not the real
clock.

**Counting open files.** Every file, pipe and socket a program has open
uses one numbered "file descriptor", and a process may only have so many
(usually 1024). Linux lists them as the entries of `/proc/self/fd`, so
`open_descriptors()` counts those, and `descriptor_limit()` asks for the
limit with `libc::getrlimit`. That is a C function, so the call is in an
`unsafe` block: Rust cannot check what C code does with the pointer it is
given, and the `SAFETY:` comment above it says why this call is fine.
`watch_descriptors` runs after every event but looks at most once a second.
It writes the count to the debug log at start-up, every 10 minutes and
whenever it grew by 100, and past 80% of the limit it shows one
notification. Its tests give the app made-up counts (`count_descriptors` is
a function pointer, like `notify`). Another test,
`every_regular_path_keeps_its_open_files_flat`, does each regular job many
times (a GPU reading through a stand-in helper, DAMX and fan speed reads,
the command runner, the settings file watcher, opening and closing the
settings window) and checks that `/proc/self/fd` holds as many entries
afterwards as before. It runs those in a separate copy of the test program
with one thread, because other tests running at the same time open files
too.

**Macros you have already used.** `format!`, `println!`, `eprintln!`,
`assert_eq!`, `matches!` and `env!` end in `!` because they are macros,
code that writes code at compile time. Use them like functions.
[Macros](https://doc.rust-lang.org/book/ch20-05-macros.html)

## 12. `src/tray.rs`: the icon and menu

**Implementing someone else's trait.** The ksni crate defines a trait
`ksni::Tray` with methods such as `icon_name`, `tool_tip` and `menu`.
`impl Tray for FahTray` provides them, and ksni calls them whenever it needs
to redraw. Methods not written here use the trait's defaults. `const
MENU_ON_ACTIVATE: bool = true;` is a constant that is part of the trait.

**Closures stored as values.** Each menu item has an `activate:
Box<dyn Fn(&mut FahTray)>`, a closure that ksni calls on a click. `Box` puts
it on the heap, and `dyn Fn` means "some closure with this signature".
[Box](https://doc.rust-lang.org/book/ch15-01-box.html). In `item()`, `move |tray: &mut
FahTray| { ... }` moves `action` into the closure, so each item remembers
its own action. Each click sends `action.clone()`: the closure must keep its
own copy for the next click.

**Menus made of menus.** The Schedule menu uses three more of ksni's item
types. A `SubMenu` holds a `Vec` of items, which can contain further
submenus. A `CheckmarkItem` shows a tick (`checked`); clicking it sends the
opposite of what it shows. A `RadioGroup` is a list of choices of which one
is `selected`; its `select` closure gets the *position* of the clicked
choice, and `if_missed_menu` looks that position up in `IfMissed::ALL`. A
`StandardItem` with `enabled: false` is a grey line of text that cannot be
clicked: `text()` uses that for the descriptions.

**Building a menu from small functions.** `schedule_menu` calls
`schedule_entry`, `if_missed_menu` and `logged_out_menu`, each returning
one `MenuItem`. The tests turn the finished menu back into indented lines
of text (`tree`), so a whole menu can be compared with what it should look
like.

**Why the settings are not in the menu.** Plasma shows a tray app's menu as
a plain Qt menu, and a Qt menu closes as soon as an item is chosen. A
settings menu had to be opened again for every change, so the menu has a
single **Settings…** item that opens the settings window (section 20).

**Where the async is.** Rust has a second way to do things at the same time:
`async` functions and an "async runtime".
([Async](https://doc.rust-lang.org/book/ch17-00-async-await.html), for
later.) ksni is written that way inside, because it talks D-Bus with the
`zbus` crate. We enable ksni's **`blocking`** feature, which hides this: in
`icon.rs`, `spawn()` starts ksni's own background thread with its async
runtime (tokio) inside. All this program sees is a normal `handle` with
normal methods. No `async` keyword appears anywhere in our code. The same is
true of `tungstenite`: it is a plain, blocking WebSocket library.

**A thread that shows only the newest: `src/icon.rs`.** `handle.update(...)`
waits until Plasma is ready, however long that takes. So it has a thread of
its own, and the main loop only leaves the newest view for it. A channel
would keep every view; here a new one replaces one that was not shown yet.
That needs a value that two threads share: a `Mutex` (only one thread at a
time may look inside) in an `Arc` (both own it), with a `Condvar`, on which
the icon's thread sleeps until the main loop says that something changed.
[Shared-State
Concurrency](https://doc.rust-lang.org/book/ch16-03-shared-state.html),
[Condvar](https://doc.rust-lang.org/std/sync/struct.Condvar.html)

## 13. `src/desktop.rs`: running other programs

`std::process::Command::new("systemctl").arg("stop").arg(SERVICE).status()`
runs a program and waits for it to finish. Waiting would freeze the main
loop, for example while KDE's password dialog is open, so each command runs
on a `thread::spawn`ed thread, and `systemctl` reports back through the event
channel like everything else.

**Questions.** `confirm` runs `kdialog` the same way, on a thread of its
own ("Delete the schedule “Evenings”?"), and `.output()` waits for the
answer. kdialog's exit status says whether the user pressed the button or
Cancel. A yes goes back to the main loop as an `Event::Menu(...)`, the same
event a menu click sends. If kdialog is missing, `Command` fails with
`ErrorKind::NotFound`, and a notification says so.

**Pure functions for what can be tested.** `missed_notification_args` and
`missed_dialog_args` only build the list of arguments for a question, and
`missed_choice` only reads an answer. The tests call them directly; only
the few lines that really start a program are left untested.

**Starting at login.** `autostart_enabled` reads one small file and
`set_autostart` writes or removes it. Their test does it all in a temporary
directory.

**Starting folding at boot.** `read_boot_start` runs `systemctl is-enabled
fah-client.service` on a thread and sends the answer back as
`Event::BootStart`. It looks only at what systemctl printed, not at its exit
status, because systemctl exits with an error code even for an ordinary
answer like "disabled". `change_boot_start` runs `systemctl enable` or
`disable`; systemd then asks polkit, and KDE shows its password dialog, so
this one can take as long as you need to type. That is why it, too, runs on
its own thread. The App calls both through function pointers
(`read_boot`, `change_boot`), so the tests can put in functions that only
note what was asked.

## 14. `src/localtime.rs`: clocks and time zones

Schedules are written in local time ("06:00 on weekdays"), but the
program counts time as whole seconds since 1970 in UTC, the way the system
clock does. This file converts between the two. Read its top comment, then
`to_utc`.

**A trait for "something that knows the time zone".** `Zone` has one
method, `offset_at`: how far local time is ahead of UTC at a moment. The
real zone (`LocalZone`) asks the C library; the tests use `TestZone`, a
made-up zone that is just a list of the moments its offset changes (one
for spring, one for autumn, say), so every test gives
the same answer on every computer, whatever its time zone. Functions take
`zone: &dyn Zone`: "a reference to any type that implements `Zone`".
[Trait objects](https://doc.rust-lang.org/book/ch18-02-trait-objects.html)

**Calling C: `unsafe`.** `localtime_r`, `nl_langinfo` and `strftime` are C
functions (declared in the `libc` crate; `tzset` is declared here with
`unsafe extern "C"`). Rust cannot check what C code does with memory, so
each call sits in an `unsafe { }` block, and a `// SAFETY:` comment says
why it is fine. `std::mem::zeroed()` makes a C struct full of zeros, and
`CStr::from_ptr` reads a C string (bytes ending in a zero) into Rust.
[Unsafe Rust](https://doc.rust-lang.org/book/ch20-01-unsafe-rust.html)

**The two awkward days a year.** When clocks spring forward, 02:30 never
happens; when they fall back, 02:30 happens twice. `to_utc` picks a rule
for both (the moment of the jump, and the first time) and the tests
`spring_forward_skips_an_hour` and `fall_back_repeats_an_hour` check them. Writing the rule down as a
test first is the easiest way to get code like this right.

**`impl Display`.** `impl std::fmt::Display for Date` lets `format!("{date}")`
write a date as `2026-12-24`, the way `{}` works for numbers.
[Display](https://doc.rust-lang.org/std/fmt/trait.Display.html)

`Clock` decides between "2:15 PM" and "14:15" from the language setting.
`main` switches the C library to that setting with `setlocale` before
anything else runs.

## 15. `src/schedule.rs`: the schedule file

Like `config.rs` (section 7), but for `schedule.toml`, and with more to
check.

**Your own `Deserialize`.** serde can read most types by `derive`, but a
time of day is written `"06:00"` in the file and kept as minutes in the
program. `impl<'de> Deserialize<'de> for TimeOfDay` says how: read a
`String`, then `TimeOfDay::parse` it, and on a mistake return
`serde::de::Error::custom("...")`. The toml crate adds the line number, so
the menu can say "line 7: "25:00" is not a time". The `'de` is a
*lifetime* parameter that serde's trait needs; you can copy it as it is.
[Lifetimes](https://doc.rust-lang.org/book/ch10-03-lifetime-syntax.html)

**serde attributes.** `#[serde(default)]` fills in a missing field,
`#[serde(default = "switched_on")]` with a function's value, and
`#[serde(deserialize_with = "read_cause")]` reads one field with a function
of ours. `deny_unknown_fields` turns a typo such as `end_acton` into an
error instead of silently ignoring it.

**Checks serde cannot do.** After reading, `check` looks at each whole
schedule: a name, days *or* a date (not both), at least one window, a
cause from the list. Its `Result<(), String>` is `Ok(())` ("nothing to
report") or the first problem, in words.

**Writing.** `file_text` builds the file by hand with `format!`, so it
keeps the explanation at the top and a fixed order; `save` writes a
temporary file and renames it over the old one, as `config::save` does.

## 16. `src/timetable.rs`: what should happen when

Only plain functions: schedules, a zone and a moment in, an answer out.
No clock, no files, no client. That makes it the easiest file to test, and
the most tested.

**From rules to a list.** `Timetable::new` turns every window of every
schedule on every day in a range into a `Run` (a start and an end in
UTC). `runs.sort_by_key(|run| (run.start, run.listed()))` sorts them by a
*tuple*: by start, and for equal starts by the order in the file. Tuples
compare field by field.

**`Reverse`.** `max_by_key(|run| (run.start, Reverse(run.listed())))`
finds the run that started last, and among equal starts the one listed
*first*: `std::cmp::Reverse` turns a comparison around.

**Blocks.** Runs that overlap or touch are joined into a block, which is
how "fold until the last overlapping window ends" falls out without a
special case. `wanted_at`, `next_change` and `last_change` answer the
three questions the rest of the program asks: what is wanted now, what
happens next, and what was the last change since a moment.

**Lifetimes in a struct.** `Timetable<'a>` keeps a `&'a Schedules`: a
reference that must not outlive the schedules it points to. The compiler
checks that, so a timetable can never refer to schedules that are gone.

## 17. `src/scheduler.rs`: acting on changes

Read the rules in its top comment: they are the "What wins" list of the
README in code.

**Decide here, do elsewhere.** `check` does not talk to the client. It
returns an `Outcome`, a list of `Step`s (`Do(Act)`, `SetCause`, `Ask`,
`Report`), and the caller carries them out: the tray in `app.rs`, the
timer run in `runner.rs`. The same decisions serve both, and the tests
only look at the steps.

**What to remember.** `Memory` (saved as JSON with `serde_json`) holds the
last check, the cause to switch back to, and the change waiting to be
made. `#[serde(skip)]` on `asked` keeps that field out of the file: a new
tray should ask again. `#[serde(default)]` on the struct lets an older
file without a newer field still load.

**Edge-triggered.** Only *changes* are acted on. Between two checks,
`timetable::last_change` finds the latest one; if it is more than `LATE`
old, it was missed, and "If a schedule was missed" decides. Because only
the moment of a change matters, a Pause from the menu in the middle of a
window stays until the next change, without any extra code.

## 18. `src/causes.rs`: the list of causes

**Running a program and reading its output.** `refresh` runs `curl` with
`Command::new("curl").args([...]).output()` and reads its `stdout`, the
same as `desktop.rs` does with `kdialog`. `--max-time 10` makes sure it
ends; `editor.rs` waits for it at most 1.5 seconds with `recv_timeout` on
a channel, and otherwise uses the list it already had.

**Never trust an answer from the network.** `parse` reads the server's
JSON with serde_json, lowercases each name, leaves out "unspecified" and
anything with characters a cause never has (`filter`), and sorts the rest
as Web Control does (`sort`, `dedup`, then `insert(0, ...)` puts "any" in
front). Only what passes can ever be sent to the
client.

**A constant array.** `BUILT_IN: [&str; 8]` is the list shipped with the
program: an array whose length is part of its type.

## 19. `src/editor.rs` and `src/editor.qml`: the form

The form is not Rust: it is QML, Qt's language for windows, run by the
`qml6` program from Qt. Rust and QML talk through text.

**A file inside the program.** `include_str!("editor.qml")` puts the
contents of `editor.qml` into the program when it is compiled, as a
`&'static str`. At run time it is written to `/run/user/<uid>`, shown with
`qml6`, and deleted afterwards. Nothing else needs to be installed.

**JSON in, a line out.** `input_json` builds the form's input with the
`serde_json::json!` macro, which looks like JSON inside Rust. It goes to
`qml6` as an argument; the form reads it from `Qt.application.arguments`.
On Save, the form prints one line starting with `FAH-TRAY-RESULT ` and
quits. `read_result` finds that line (searching from the end with
`.rev().find_map(...)`), reads the JSON, and checks it with the same rules
as the file, so the form cannot save anything the file would refuse.

**QML in a few words.** `editor.qml` is a tree of items (`ColumnLayout`,
`Label`, `ComboBox`, `CheckBox`…), each with properties. A property can be
an expression, such as `visible: !untilMode`, and Qt updates it whenever
what it depends on changes. The functions in it are JavaScript. The
overlap warnings are worked out there, while you type.

**Waiting without freezing.** `open` runs everything on a thread of its
own, like the questions in `desktop.rs`, and sends `Event::EditorDone` back
to the main loop when the window closes.

## 20. `src/settings_window.rs` and `src/settings.qml`: the settings window

The settings window is QML too, run by `qml6` like the schedule editor.
The difference: it stays open while the tray goes on working, so the two
must talk the whole time, not just once at the end.

**Tray to window: a file.** `state_json` puts everything the window shows
into one JSON text: every setting's name, description, value and choices,
plus a few things only the window needs (`Extras`). After every event,
`App::update_window` writes it to `/run/user/<uid>/fah-tray-settings.json`,
but only when it changed, and always to a temporary file that is then
renamed, so the window never reads half a file. The window reads the file
four times a second with JavaScript's `XMLHttpRequest`. (QML has no other
way to read a file. Qt only allows it for local files when the
environment variable `QML_XHR_ALLOW_FILE_READ=1` is set, which `command`
does.)

**Window to tray: lines of text.** For each change you make, the window
prints one line, `FAH-TRAY-CHANGE {"choose":"gpu_threshold_percent","value":"12"}`.
`open` starts `qml6` with its output going into a pipe
(`Stdio::piped()`), and `watch`, on a thread of its own, reads that pipe
line by line with `BufReader::read_until` and sends each line to the main
loop as `Event::SettingsWindow`. The main loop checks it with
`read_message`, using the same checks as everything else (`Number::check`,
`check_program_name`, …), and only then uses it. A refused change goes back
to the window in the next state file (`Extras::problems`), which shows it
in red.

**Only what you did.** The window only sends a change when you act:
`onActivated` of a list, `onToggled` of a checkbox, `onClicked` of a
button. Those signals come from your mouse or keyboard, never from the
window updating itself from the state file. That is why a setting changed
elsewhere is never overwritten with an old value.

**Hiding a secret.** The line with CoolerControl's token travels in
`RawLine`, whose `Debug` (what `{:?}` prints) is written by hand to say
`<a line from the settings window>`, so no log ever shows it.

**Sharing a child process between threads.** The `Child` (the running
`qml6`) is needed by two threads: `watch` waits for it to end, and the main
loop kills it when the tray quits (`Stop::close`). `Arc<Mutex<Child>>`
shares it: `Arc` lets two threads own it, `Mutex` lets only one use it at a
time. `watch` never holds the lock while it waits; it asks `try_wait` every
50 ms instead, so `close` never has to wait.

**Testing a window without a screen.** With `QT_QPA_PLATFORM=offscreen`,
Qt draws into memory instead of onto a screen. The test
`the_window_loads_and_every_setting_comes_back_unchanged` starts the real
window that way with the word `selftest`, and `runSelfTest` at the end of
`settings.qml` then does what you would: it chooses every setting as it is
shown, answers Cancel to each question and then Delete. The test reads the
lines it printed, applies them to a copy of the settings with
`settings::apply`, and checks that nothing changed.

## 21. `src/runner.rs`: running while you are logged out

**One program, two jobs.** `main` checks its first argument:
`std::env::args().nth(1).as_deref() == Some("--run-schedule")`. If it is
there, `runner::run()` checks the schedules once and
`std::process::exit(code)` ends the program with its exit code, before
any tray starts. The systemd timer runs `fah-tray --run-schedule` once a
minute.

**A lock that cleans up after itself.** `claim` binds a Unix socket with
a name in Linux's *abstract* namespace
(`SocketAddr::from_abstract_name`): it is not a file, so nothing is left
behind if the program crashes; the kernel frees the name when the process
ends. `ScheduleLock` holds the listener in a field it never reads (`_held`):
owning it is the point. When the lock is dropped, the name is free again.
The single-instance lock in `main.rs` works the same way.
[Drop](https://doc.rust-lang.org/book/ch15-03-drop.html)

**Talking to systemd.** `switch_logged_out` runs `systemctl --user enable
--now fah-tray-schedule.timer` and `loginctl enable-linger` on a thread,
like `change_boot_start` in section 13, and undoes the first if the second
fails. `timer_state` only reads what `systemctl is-enabled` printed, so the
test can feed it every answer systemd gives.

**Messages for the journal.** When systemd runs a program, it sets
`JOURNAL_STREAM`; lines starting with `<4>` or `<5>` are then saved as a
warning or a notice. `journal_line` adds that prefix only then, so the
same program prints plain lines in a terminal.

## 22. `extras/`: the battery check (Python), and the timer

Not Rust: the tray package also installs a small Python program, run as
root by systemd, which stops the client on battery and starts it again on
AC power (see the README's "Battery and network extras"). It is written the
same way as the Rust code: the decisions are plain functions
(`on_battery`, `folding_allowed_on_battery`, `decide`) and
`test_fah_tray_battery.py` tests them without a laptop, against fake
`/sys/class/power_supply` folders and the same recording of a real client
that the Rust tests use.

`fah-tray-schedule.timer` and `fah-tray-schedule.service` are two small
systemd unit files: the timer starts the service at the start of every
minute, and the service runs `fah-tray --run-schedule` (section 21). Each
line has a comment saying what it does.

## 23. `src/fans/`: fans while folding

The fan code is a folder of its own, a **module with submodules**:
`src/fans/mod.rs` is the module, and each `pub mod damx;` line in it
brings in `src/fans/damx.rs` as `fans::damx`. `main.rs` only says
`mod fans;`. [Separating Modules into Different
Files](https://doc.rust-lang.org/book/ch07-05-separating-modules-into-different-files.html)

**One trait, five apps.** The tray never writes to the fans itself (that
needs root); it asks a fan-control app that already runs as a system
service. `FanApp` in `mod.rs` is the **trait** every app implements:
`read` (what the app is set to now), `set`, `fan_count`, and several methods
with a default body (`same`, `takes_rpm` and others) that only some apps
override. The
rest of the code holds a `Box<dyn FanApp>` and never knows which app it
is talking to. `open` returns the app chosen in Settings, or with
Auto-detect the first one that answers. [Using Trait Objects That Allow
for Values of Different
Types](https://doc.rust-lang.org/book/ch18-02-trait-objects.html)

**Sockets, two ways.** `damx.rs` and `nbfc.rs` talk JSON over a Unix
socket (`std::os::unix::net::UnixStream`), with a time limit on every
read and write. DAMX sends no end marker, so `read_reply` keeps reading
until what came in is complete JSON: serde's error has `is_eof()` for
"not finished yet". NBFC ends each message with a line saying `END`.

**Running programs that may hang.** `commands.rs` has a `Commands`
trait with one method, `run`. `RealCommands` starts the program with
`std::process::Command`, in a process group of its own
(`CommandExt::process_group`), so that everything it starts that stays
in that group can be stopped together (a program can leave it with
`setsid`; the runner then gives up on it instead). Its pipes are made
non-blocking, and one loop writes its input, reads its output and checks
whether it ended (`try_wait`), waiting in between with `libc::poll`: no
extra threads, so nothing is left behind waiting when a program is given up
on after 15 seconds. asusctl, CoolerControl (through `curl`), custom
commands and the GPU helper (section 5) all go through it, so
the tests swap in `FakeCommands`, which answers from a list and records
what was asked. The trait says `Send + Sync`, and `Setup` holds it in an
`Arc`: several apps share one runner, and the fan thread owns them.
[Shared-State
Concurrency](https://doc.rust-lang.org/book/ch16-03-shared-state.html)

**The rules as plain functions.** `plan.rs` says what is *wanted*; it never
touches a fan. `wanted` gets the `Memory` (what the tray has done, saved as
`fan-state.json` in the state folder so it survives a crash) and a
`Situation` (what the client does, which window is open, the time), and
returns the goal, or `None`. `end_hold` says where the fans go afterwards.
Because time comes in as a number, a test can say "ten seconds later"
without waiting.

**A control loop on a thread.** `worker.rs` closes the difference between
what is wanted and what is. `run` is the fan thread's loop: it waits for
messages (`ToFans`) with `recv_timeout`, and calls `Worker::check` for each
and every two seconds. A check always asks the same three questions: what
should the fans be now (`act`), what are they really doing (`look` asks the
app, `read_speeds` the sensors), and is there a difference (`send_up`,
`put_back`). It does not try to know everything that could go wrong in
between; whatever it was, the next check sees the difference and sends the
setting again. Read `check`, then `act`, then `keep` and `put_back`.

The pieces around it are small files. `follow.rs` says what the speeds should
look like after a setting was sent (`Expect`) and whether they do.
`profile.rs` notices every write of the thermal profile, which may reset the
fans on some laptops: the kernel tells whoever waits on that file with `poll`,
also when the same profile is written again. `limits.rs` has every time and
limit in one place.

The main loop in `app.rs` tells the fan thread when the client does something
else; the fan thread sends `Event::Fans` back for the settings window and the
tooltip, through the same Event channel as everything else. So a fan app that
is slow to answer never freezes the menu. `ToFans::Quit` carries a
`Sender<Vec<String>>`: the main loop waits on it for the last lines of the
debug log, which gives the fan thread time to put the fans back. It waits 15
seconds at most, so they may not be back when the tray exits. Then
`fan-state.json` still says so, and the next start (or the logged-out runner)
goes on with it.
[Using Message Passing to Transfer Data Between
Threads](https://doc.rust-lang.org/book/ch16-02-message-passing.html)

**RPM.** `rpm.rs` finds the fans' speed sensors in `/sys/class/hwmon`
(reading those files needs no root). `measure.rs` steps the fans through
the levels and builds a `Table` of level → RPM per fan; it reaches the
world only through the `Probe` trait, so the tests measure a pretend
laptop. `FanTable::level_for` works out a level between two measured
points along a straight line. After the levels are set, `Correction`
waits until three readings agree, then `nudge`s the levels at most three
times.

**Quitting cleanly on a signal.** When you log out, the tray gets
SIGTERM. `quit_signals.rs` installs a signal handler for SIGTERM, SIGINT
and SIGHUP with `libc::sigaction`. A handler can interrupt any code at
any moment, so it may do almost nothing: this one only writes one byte
to a pipe (`libc::pipe2`), and a thread that reads the other end sends
`CloseTray`, like **Close tray only** in the menu. Why not block the signals and wait for
them with `sigwait`? Every program the tray starts would inherit the
blocked signals (Rust's `Command` keeps the mask), and ignore SIGTERM at
logout; handlers, unlike the mask, are reset when a program starts.
These are C functions, so they are called in `unsafe` blocks, each with
a comment saying why it is sound. [Unsafe
Rust](https://doc.rust-lang.org/book/ch20-01-unsafe-rust.html)

The test for it runs the test program a second time
(`std::env::current_exe()`), so that the handlers are installed only in
that process, starts `cat /proc/self/status` from it and reads which
signals `cat` has blocked.

**Tests that never touch real fans.** `damx.rs` has a `FakeDaemon`: a
real Unix socket in a temporary folder, answering like DAMX's daemon
does (and sending each answer in two pieces, to test `read_reply`). The
`/sys` folders for fan speeds and the charger are imitated by small
folders in a temporary directory. `test_app` replaces starting the fan
thread with a recorder, so the App tests never start one.

**A pretend laptop, and a judge.** In `sim.rs`, `Machine` is a laptop on which
what DAMX says (`number`) and what the fans do (`real`) are two things, with a
switch for everything a real one might do: ignore a write, drop the fans when
a profile is written, fail to read. The module `at_random` lets hours of
pretend time pass on it, with things happening at random moments (always the
same ones for the same `seed`, so a failure can be repeated), and compares
the fans every second with a `Judge` that works out for itself what they
should be. Such a test finds the combinations nobody thinks of.

`fans/mod.rs` compiles the file twice, the second time as `sim_anv15`, whose
fans are as fast as those of a real laptop that was measured. So every test
runs with both.

## Running the tests

```bash
cargo test                       # all unit tests
cargo test autopause             # only tests with "autopause" in their name
cargo test timetable             # only the timetable's tests
cargo test fans                  # only the fan tests
FAH_TRAY_LONG_TEST=100 cargo test at_random   # much more of the random one
cargo test live_client -- --ignored   # needs a running client, and really
                                      # sends it Fold and Pause
```

The battery check's tests, from the `extras` folder:

```bash
python3 -m unittest -v test_fah_tray_battery
```

[Controlling How Tests Are
Run](https://doc.rust-lang.org/book/ch11-02-running-tests.html) explains
these options.

## Exercises

1. Show each work unit's base credit (the client's
   `units[n].assignment.credit`; the recording has 3113) in its tooltip line.
   Start in `state.rs`: add a field to `Unit`, fill it in `read_units`, and
   extend `fold_creates_a_running_cpu_unit_with_ppd`. Then show it in
   `app.rs` (`view`) and fix the test `tooltip_lines`.
2. Make the poll interval a setting in the settings window (choices 1, 2,
   5 s). Add a `Number` variant in `settings.rs` and follow the compiler's
   errors to every `match`; then add a field to `Config`, and pass the value
   to `gpu.rs` (`monitor` needs it). The window shows every `Number` by
   itself (`state_json`); the README test then asks for the new
   description in README.md.
3. Add a test to `autopause.rs` for a game whose GPU use drops below the
   threshold for one reading every 20 seconds. What should happen? Does it?
4. Add a third ready-made schedule to the Schedule menu: "Nights, 11:00 PM
   to 7:00 AM, then Pause". Add a variant to `Preset` in `event.rs` and
   follow the compiler's errors (`preset_schedule` and `preset_words` in
   `app.rs`); then extend the tests `presets_are_added_once_and_start_at_once`
   and `the_schedule_menu`.
5. In `timetable.rs`, write a test for a window from 01:00 to 04:00 on the
   night the clocks fall back from 03:00 to 02:00 (use a `TestZone`). How
   long does it fold? Is that what you expected?
