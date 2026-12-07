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

Cargo is Rust's build tool and package manager: [Hello,
Cargo!](https://doc.rust-lang.org/book/ch01-03-hello-cargo.html).
`Cargo.toml` lists the libraries ("crates") the program uses. Each has a
comment saying why. `Cargo.lock` records their exact versions, so every build
uses the same code.

The design in one picture (also at the top of `main.rs`):

```text
  client.rs  (WebSocket) --+
  gpu.rs     (GPU monitor) +--> Event channel --> main loop (app.rs) --> tray (tray.rs)
  tray.rs    (menu clicks) +                         |  |
  desktop.rs (systemctl)  -+                         |  +--> Command channel --> client.rs
                                                     +-----> GPU control (on/off) --> gpu.rs
```

Several parts run at the same time on their own **threads**. They never
share data; they send messages through **channels** to one main loop. That
loop owns all the state and is the only place that changes it. Keep this
picture in mind; every file is one box in it.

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

**`let ... else`.** `let Some(_lock) = single_instance_lock() else { ...;
return; };` means: if the function returned `Some(value)`, call the value
`_lock` and go on; otherwise run the `else` block, which must leave the
function. [if let and
let...else](https://doc.rust-lang.org/book/ch06-03-if-let.html)

**`match` on a `Result`.** `tray.assume_sni_available(true).spawn()` returns
`Ok(handle)` or `Err(error)`. The `match` handles both cases, and Rust refuses
to compile if one is forgotten. [match](https://doc.rust-lang.org/book/ch06-02-match.html)

**The main loop.** `event_receiver.recv_timeout(Duration::from_secs(1))`
waits for the next event, but at most one second. The `match` turns its
three possible results into an event: a real one, `Event::Tick` when the
second ran out with nothing happening (so time-based checks still run, see
section 11), or leaving the loop if the channel closed (it never does here,
because `app` keeps a sender). Each event goes to `app.handle(event)`, and
the new `view` goes to the tray with `handle.update(|tray| tray.view =
view)`, but only if it differs from the one shown (`shown`), so Plasma is
not asked to redraw for nothing.

`single_instance_lock` shows **`Option`**: a function that may have nothing
to return gives `Option<T>`, either `Some(value)` or `None`. `.ok()?` turns
an error into `None` and returns it early (more on `?` in section 3). Its
`for _ in 0..20` loop tries again 20 times, 100 ms apart: `0..20` is a
*range*, and `_` says the loop does not need the number.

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
`WouldBlock` or `TimedOut`, which the `match` treats as "nothing yet". This
is how to do two things on one thread without `async`.

**Match guards.** `Err(tungstenite::Error::Io(error)) if error.kind() == ...
=>` matches only when the `if` also holds.
[Match guards](https://doc.rust-lang.org/book/ch19-03-pattern-syntax.html#adding-conditionals-with-match-guards)

**References.** `talk(socket, &events, &commands, &mut last_state_command)`
passes *references*: `&x` lets the function read `x`, and `&mut x` lets it
change `x`, without taking ownership. The caller keeps the values. Here
`run()` owns `last_state_command` (when the last command was sent) and lends
it to each connection in turn, so the 1.1 s gap between commands holds even
across reconnections. Rust allows either many `&` references or one `&mut`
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
`parent` does. You rarely need to write lifetimes; this is the one place.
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

## 5. `src/gpu.rs`: asking the NVIDIA driver

**The boundary.** All calls to NVIDIA's library are in one function,
`gpu_processes()`, which returns a plain `Vec<GpuProcess>`. Everything that
*decides* something (autopause.rs) only ever sees such lists, so it can be
tested without a GPU. Keeping "talk to the outside world" separate from
"decide" is the most useful design habit in this program.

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
   does *not* wake it. If the GPU is asleep, it skips NVML altogether.

**Switching a thread on and off with a channel.** `monitor()` runs on its own
thread for the whole program, but it only reads the GPU while the main loop
wants it to. The main loop sends `true` or `false` down a second channel,
`control`. `control.recv_timeout(POLL_INTERVAL)` waits for such a message *or*
for 2 seconds to pass, whichever comes first. A message changes `reading`; a
timeout means "time for the next reading". `Err(RecvTimeoutError::Disconnected)`
means the main loop has gone, so the thread ends. One `match` on the result
covers all three cases. [Message
passing](https://doc.rust-lang.org/book/ch16-02-message-passing.html)

**Functions as arguments.** `monitor()` only calls `monitor_with(events,
control, gpu_processes)`: the function that reads the GPU is passed in, as a
value of type `fn() -> Result<...>`. The test passes a fake one instead.

**Panics.** When Rust code hits a bug it cannot handle, it *panics*: the
thread stops. Here that would end the GPU monitor for good, and a pause of
ours would never end. `std::panic::catch_unwind(read)` runs `read` and turns
a panic into an `Err`, so the thread carries on. This is not for ordinary
errors (those are `Result`s); it is a safety net around code we do not
control, here NVIDIA's library.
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

**`retain` and `entry`.** `self.above_since.retain(|name, _| above.contains(name))`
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

The Settings menu, the dialogs, the comments in the settings file and the
README all describe the same settings. If each had its own copy of the
words, they would soon disagree. So each setting's name, one-sentence
description, menu choices and allowed range live here, once.

**Enums with methods.** `Number` (GPU threshold, Pause after, Resume after)
and `Switch` (the on/off settings) are enums without data. Their methods
answer questions with a `match`: `number.name()`, `number.description()`,
`number.range()`. Adding a setting means adding a variant, and the compiler
then points at every `match` that must handle it.

**Getting and setting a field by name.** `number.get(&config)` and
`number.set(&mut config, value)` pick the right field of `Config`, so the
menu code can treat all three numbers the same way.

**Checking input.** `Number::check` and `check_program_name` take what
someone typed and return `Result<value, String>`: the value, or a sentence
saying what is wrong, which the dialog shows. `text.trim().parse::<u64>()`
turns text into a number (or fails), and `(min..=max).contains(&value)`
checks the range. `..=` makes a range that includes its last number.

**`Change`.** One enum describes every change the user can ask for
(`Change::Number(Number::Threshold, 12)`, `Change::AddIgnored(name)`, …).
The menu and the dialogs only *describe* a change and send it to the main
loop; app.rs decides what it means. That is the same split as everywhere
else in this program.

**An enum with a default.** `BootStart` (`Unknown`, `On`, `Off`,
`Unavailable(reason)`) says whether the client starts at boot.
`#[derive(Default)]` with `#[default]` on `Unknown` makes `Unknown` the
value `BootStart::default()` gives, so `SettingsView::default()` still
works. `BootStart::from_systemctl` turns the one word that
`systemctl is-enabled` prints into it with a `match` on text (`match
output.trim() { "enabled" => ..., "disabled" | "enabled-runtime" => ...,
other => ... }`); `|` means "or", and `other` catches every other word and
names it.

**A test that reads the README.** `include_str!("../../README.md")` puts the
README into the test program, and the test checks that every description
appears in it word for word, so the documentation cannot fall behind.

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
Settings menu.

**Applying a settings change.** `change_setting` makes a changed copy of the
config, and `use_config` swaps it in with `std::mem::replace`, which puts
the new value in a field and hands back the old one. Comparing old and new
then says exactly what changed: auto-pause switched off (give back its pause
with `resume`), switched on (create an `AutoPause`, start the monitor), new
numbers (`AutoPause::set_settings`, which keeps a pause in progress), or the
debug log switched. Finally `save_config` rewrites the file.

**`if let` with a condition.** `if let Some((note, at)) = &self.note &&
self.now.duration_since(*at) < NOTE_TIME { ... }` matches *and* checks a
condition in one `if`; both must hold. (These "let chains" need Rust's 2024
edition, which this project uses.)

**Tests that record what happened.** `notify` and `ask` are plain function
pointers, which cannot remember anything themselves. The tests' versions
push into a `thread_local!` list instead: a variable that each test thread
has its own copy of, so tests running at the same time do not see each
other's notifications.

**Function pointers.** The field `notify: fn(&str, &str, &str)` holds a
*function*. Normally it is `desktop::notify`; the tests store a function that
does nothing, so running the tests does not pop up notifications.
[Function pointers](https://doc.rust-lang.org/book/ch20-04-advanced-functions-and-closures.html#function-pointers)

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
  off) and tells the GPU monitor when the answer changes. It uses a match
  guard (`Some(auto_pause) if !wanted => ...`) to forget old readings only
  when switching off.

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

**Menus made of menus.** The Settings menu uses three more of ksni's item
types. A `SubMenu` holds a `Vec` of items, which can contain further
submenus. A `CheckmarkItem` shows a tick (`checked`); clicking it sends the
opposite of what it shows. A `RadioGroup` is a list of choices of which one
is `selected`; its `select` closure gets the *position* of the clicked
choice, so `number_menu` keeps the values in a `Vec` (moved into the
closure) and looks the position up there. A `StandardItem` with `enabled:
false` is a grey line of text that cannot be clicked: `text()` uses that
for the descriptions.

**Building a menu from small functions.** `settings_menu` calls
`switch_menu`, `number_menu` and `ignore_menu` for the parts that look the
same, each returning one `MenuItem`. The tests turn the finished menu back
into indented lines of text (`tree`), so a whole menu can be compared with
what it should look like.

**Not waking the GPU for a menu.** "Add a program using the GPU now" is built
from the last GPU reading that app.rs kept (`SettingsView::using_gpu`), never
from a new one. Building a menu must not wake the laptop's GPU.

**Where the async is.** Rust has a second way to do things at the same time:
`async` functions and an "async runtime".
([Async](https://doc.rust-lang.org/book/ch17-00-async-await.html), for
later.) ksni is written that way inside, because it talks D-Bus with the
`zbus` crate. We enable ksni's **`blocking`** feature, which hides this: in
`main.rs`, `spawn()` starts ksni's own background thread with its async
runtime (tokio) inside. All this program sees is a normal `handle` with
normal methods. No `async` keyword appears anywhere in our code. The same is
true of `tungstenite`: it is a plain, blocking WebSocket library.

## 13. `src/desktop.rs`: running other programs

`std::process::Command::new("systemctl").arg("stop").arg(SERVICE).status()`
runs a program and waits for it to finish. Waiting would freeze the main
loop, for example while KDE's password dialog is open, so each command runs
on a `thread::spawn`ed thread, and `systemctl` reports back through the event
channel like everything else.

**Dialogs.** `ask` runs `kdialog` the same way, on a thread of its own, and
`.output()` collects what was typed. kdialog's exit status says whether the
user pressed OK. `answer` loops: ask, check (settings.rs), and on a mistake
show it with `kdialog --sorry` and ask again; Cancel ends it. A valid answer
goes back to the main loop as `Event::Menu(MenuAction::Change(...))`, the
same event a menu click sends. If kdialog is missing, `Command` fails with
`ErrorKind::NotFound`, and a notification says so.

**Pure functions for what can be tested.** `input_args` and `reset_args`
only build the list of kdialog's arguments, and `check` only checks text.
The tests call them directly; only the few lines that really start kdialog
are left untested.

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

## 14. `extras/`: the battery check (Python)

Not Rust: the tray package also installs a small Python program, run as
root by systemd, which stops the client on battery and starts it again on
AC power (see the README's "Battery and network extras"). It is written the
same way as the Rust code: the decisions are plain functions
(`on_battery`, `folding_allowed_on_battery`, `decide`) and
`test_fah_tray_battery.py` tests them without a laptop, against fake
`/sys/class/power_supply` folders and the same recording of a real client
that the Rust tests use.

## Running the tests

```bash
cargo test                       # all unit tests
cargo test autopause             # only tests with "autopause" in their name
cargo test -- --ignored          # the live test (needs a running client)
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
2. Make the poll interval a setting in the Settings menu (choices 1, 2, 5 s).
   Add a `Number` variant in `settings.rs` and follow the compiler's errors
   to every `match`; then add a field to `Config`, and pass the value to
   `gpu.rs` (`monitor` needs it).
3. Add a test to `autopause.rs` for a game whose GPU use drops below the
   threshold for one reading every 20 seconds. What should happen? Does it?
