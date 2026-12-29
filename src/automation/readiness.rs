//! Condition-based waiting: ask the game itself whether it will accept a tap.
//!
//! `GameField::onTouchesEnded` in libMyGame.so (Atomas 3.2, build 604) silently
//! drops a tap unless this holds:
//!
//! ```text
//! userInteractionEnabled && allStill && !needsCheck && !colliding
//! ```
//!
//! `allStill` is recomputed every frame by `GameField::update`: every atom has
//! reached its target angle and full radius, nothing is merging, and the 0.15 s
//! pause after each fusion is over. Cosmetic effects (the Plus glow, particles)
//! do not affect it. We read those flags from `/proc/<pid>/mem` through one
//! long-lived root `adb shell`. Nothing is injected and nothing is written.
//!
//! Offsets are only valid for one build, so `attach` compares the library's ELF
//! build ID and refuses anything else. Callers then fall back to the fixed delay.

use anyhow::{Context, Result, bail, ensure};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const PACKAGE: &str = "com.sirnic.atomas";
const POLL_INTERVAL: Duration = Duration::from_millis(15);
const SHELL_TIMEOUT: Duration = Duration::from_secs(5);

/// Addresses and field offsets for the arm64 libMyGame.so with `BUILD_ID`.
mod layout {
    pub const BUILD_ID: [u8; 20] = [
        0x3a, 0xf2, 0x41, 0xcd, 0x3e, 0xd7, 0xbb, 0x37, 0x50, 0xb0, 0x1a, 0x63, 0xb7, 0xd6, 0x9b,
        0x7f, 0x78, 0x65, 0x44, 0x98,
    ];
    /// Location of the build ID bytes, relative to the library base.
    pub const BUILD_ID_ADDR: u64 = 0x210;

    // Static pointers (.bss), relative to the library base.
    pub const DIRECTOR: u64 = 0x920610;
    pub const OVERLAY_MANAGER: u64 = 0x91f888;

    // An object's first word points 0x10 past its class's vtable symbol.
    pub const GAME_FIELD_VTABLE: u64 = 0x8b32c8 + 0x10;
    /// SceneGame and its subclasses: Genf, Time, Tutorial, Zen.
    pub const SCENE_GAME_VTABLES: [u64; 5] = [
        0x8bd438 + 0x10,
        0x8beaf8 + 0x10,
        0x8bf340 + 0x10,
        0x8bfb88 + 0x10,
        0x8c03d0 + 0x10,
    ];

    // cocos2d::Director
    pub const DIR_BLOCK: u64 = 0x148;
    pub const DIR_BLOCK_LEN: usize = 0x90;
    pub const DIR_PAUSED: u64 = 0x148;
    pub const DIR_TOTAL_FRAMES: u64 = 0x14c;
    pub const DIR_RUNNING_SCENE: u64 = 0x158;
    pub const DIR_STOPPED: u64 = 0x1d0;

    // cocos2d::Node: std::vector of children
    pub const NODE_CHILDREN: u64 = 0x178;

    // SceneGame
    pub const SCENE_PAUSED: u64 = 0x374;
    pub const SCENE_FIELD: u64 = 0x388;

    // GameField
    pub const GF_BLOCK: u64 = 0x6b0;
    pub const GF_BLOCK_LEN: usize = 0xa8;
    pub const GF_RING_BEGIN: u64 = 0x6b0;
    pub const GF_RING_END: u64 = 0x6b8;
    pub const GF_CENTER: u64 = 0x6e0;
    pub const GF_ALL_STILL: u64 = 0x718;
    pub const GF_WAS_STILL: u64 = 0x719; // allStill at the end of the previous frame
    pub const GF_NEEDS_CHECK: u64 = 0x71a;
    pub const GF_INTERACTION: u64 = 0x71c;
    pub const GF_COLLIDING: u64 = 0x734;
    pub const GF_GAME_OVER: u64 = 0x754;

    // Bubble (one atom)
    pub const BUBBLE_VALUE: u64 = 0x350; // u32 value (atomic number - 1), then u32 function

    // OverlayManager: std::vector of open overlays
    pub const OVERLAYS: u64 = 0x8;
}

/// What the game is doing, from the point of view of someone about to tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiState {
    /// A tap on the board will be accepted.
    Ready,
    /// Atoms are moving, merging, or waiting to be checked for a reaction.
    Animating,
    /// A dialog is on top of the board (new element, shop, message, pause menu).
    Overlay,
    Paused,
    /// The game has switched off board input, e.g. during a countdown.
    InputDisabled,
    GameOver,
    /// Main menu, loading, or a scene transition.
    NotInGame,
    /// Rendering is stopped: app in the background or behind an advert.
    Suspended,
}

/// The centre atom. Any accepted tap changes at least one of these fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hand {
    address: u64,
    value: u32,
    function: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub state: UiState,
    pub frame: u32,
    pub hand: Hand,
}

/// The exact board, in the numbering used by `ElementType::to_numeric`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    /// Sorted, to compare with a detection regardless of where the ring starts.
    pub ring: Vec<i16>,
    pub player: Option<i16>,
}

/// Read access to the game process. A trait so the logic is testable offline.
pub trait GameMemory {
    /// Read several `(address, length)` ranges in one round trip.
    fn read_many(&mut self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>>;

    fn read_ptr(&mut self, address: u64) -> Result<u64> {
        Ok(ptr_at(&self.read_many(&[(address, 8)])?[0], 0))
    }
}

/// Objects found by walking Director -> running scene -> SceneGame -> GameField.
#[derive(Debug, Clone, Copy)]
struct Objects {
    director: u64,
    overlays: u64,
    running_scene: u64,
    scene_game: u64,
    field: u64,
}

pub struct GameProbe<M: GameMemory> {
    memory: M,
    base: u64,
    objects: Option<Objects>,
}

pub type AdbProbe = GameProbe<AdbMemory>;

impl GameProbe<AdbMemory> {
    /// Connect to the running game. Needs a rooted device, or an emulator image
    /// without Google Play (such as the `google_apis` image from the Dockerfile).
    pub fn attach(device_serial: &str) -> Result<Self> {
        let mut shell = AdbShell::open(device_serial)?;
        if shell.run("id -u")?.concat() != "0" {
            log::info!("Restarting adbd as root to read the game state...");
            for args in [&["root"][..], &["wait-for-device"][..]] {
                Command::new("adb")
                    .args(["-s", device_serial])
                    .args(args)
                    .output()
                    .context("Failed to run adb")?;
            }
            shell = AdbShell::open(device_serial)?;
            ensure!(
                shell.run("id -u")?.concat() == "0",
                "adb has no root access on this device"
            );
        }

        let pid = shell.run(&format!("pidof {PACKAGE}"))?.concat();
        let pid: u32 = pid
            .split_whitespace()
            .next()
            .and_then(|p| p.parse().ok())
            .context("Atomas is not running")?;

        let maps = shell.run(&format!("grep -E '{PACKAGE}|libMyGame' /proc/{pid}/maps"))?;
        let mut memory = AdbMemory { shell, pid };
        let base = find_library(&mut memory, &maps)?;
        log::info!("Attached to {PACKAGE} (pid {pid}, libMyGame.so at {base:#x})");
        Ok(Self::new(memory, base))
    }
}

impl<M: GameMemory> GameProbe<M> {
    pub fn new(memory: M, base: u64) -> Self {
        Self { memory, base, objects: None }
    }

    /// Block until the game accepts board taps.
    pub fn wait_until_ready(&mut self, timeout: Duration) -> Result<Snapshot> {
        let start = Instant::now();
        let mut ready_since: Option<u32> = None;
        loop {
            let snapshot = self.snapshot()?;
            match snapshot.state {
                // Taking an atom with a Minus moves the ring's targets without
                // clearing `allStill`; the next frame does that. So Ready has to
                // survive a complete frame before we believe it.
                UiState::Ready => match ready_since {
                    Some(frame) if snapshot.frame.wrapping_sub(frame) >= 2 => {
                        log::info!("  Ready after {} ms", start.elapsed().as_millis());
                        return Ok(snapshot);
                    }
                    Some(_) => {}
                    None => ready_since = Some(snapshot.frame),
                },
                UiState::GameOver => bail!("Game over"),
                _ => ready_since = None,
            }
            if start.elapsed() >= timeout {
                bail!("Not ready after {timeout:?} (game state: {:?})", snapshot.state);
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// After a tap, block until the game has acted on it. `before` is the
    /// snapshot the tap was based on. Fails if the tap had no effect.
    pub fn wait_until_tap_registered(&mut self, before: &Snapshot, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            if self.snapshot()?.hand != before.hand {
                log::info!("  Tap registered after {} ms", start.elapsed().as_millis());
                return Ok(());
            }
            if start.elapsed() >= timeout {
                bail!("The game ignored the tap (no change after {timeout:?})");
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Read the state once, without waiting.
    pub fn snapshot(&mut self) -> Result<Snapshot> {
        if let Some(objects) = self.objects {
            if let Some(snapshot) = self.read_state(&objects)? {
                return Ok(snapshot);
            }
            self.objects = None; // the scene changed: look the objects up again
        }
        if let Some(objects) = self.locate()? {
            if let Some(snapshot) = self.read_state(&objects)? {
                self.objects = Some(objects);
                return Ok(snapshot);
            }
        }
        Ok(Snapshot { state: UiState::NotInGame, frame: 0, hand: Hand::default() })
    }

    /// Read the atoms on the board. Only meaningful while `Ready`.
    pub fn board(&mut self) -> Result<Board> {
        let field = self.objects.context("No game in progress")?.field;
        let block = &self.memory.read_many(&[(field + layout::GF_BLOCK, layout::GF_BLOCK_LEN)])?[0];
        let at = |offset: u64| (offset - layout::GF_BLOCK) as usize;
        let center = ptr_at(block, at(layout::GF_CENTER));
        let (begin, end) = (
            ptr_at(block, at(layout::GF_RING_BEGIN)),
            ptr_at(block, at(layout::GF_RING_END)),
        );
        let mut atoms = self.read_vector(begin, end)?;
        let ring_len = atoms.len();
        if center != 0 {
            atoms.push(center);
        }
        let ranges: Vec<_> = atoms.iter().map(|a| (a + layout::BUBBLE_VALUE, 8)).collect();
        let mut values: Vec<i16> = self
            .memory
            .read_many(&ranges)?
            .iter()
            .map(|b| to_numeric(u32_at(b, 0), u32_at(b, 4)))
            .collect();
        let player = (values.len() > ring_len).then(|| values.pop()).flatten();
        values.sort_unstable();
        Ok(Board { ring: values, player })
    }

    /// `None` means the cached objects are stale.
    fn read_state(&mut self, o: &Objects) -> Result<Option<Snapshot>> {
        use layout::*;
        let mut ranges = vec![
            (o.director + DIR_BLOCK, DIR_BLOCK_LEN),
            (o.scene_game, 8),
            (o.scene_game + (SCENE_PAUSED & !7), 8),
            (o.scene_game + SCENE_FIELD, 8),
            (o.field, 8),
            (o.field + GF_BLOCK, GF_BLOCK_LEN),
            (self.base + OVERLAY_MANAGER, 8),
        ];
        if o.overlays != 0 {
            ranges.push((o.overlays + OVERLAYS, 16));
        }
        let data = self.memory.read_many(&ranges)?;
        let (director, field) = (&data[0], &data[5]);
        let dir = |offset: u64| (offset - DIR_BLOCK) as usize;
        let gf = |offset: u64| field[(offset - GF_BLOCK) as usize] != 0;

        let stale = ptr_at(director, dir(DIR_RUNNING_SCENE)) != o.running_scene
            || !self.is_scene_game(ptr_at(&data[1], 0))
            || ptr_at(&data[3], 0) != o.field
            || ptr_at(&data[4], 0) != self.base + GAME_FIELD_VTABLE
            || ptr_at(&data[6], 0) != o.overlays;
        if stale {
            return Ok(None);
        }

        let overlay_open = data.get(7).is_some_and(|v| ptr_at(v, 0) != ptr_at(v, 8));
        let paused =
            data[2][(SCENE_PAUSED & 7) as usize] != 0 || director[dir(DIR_PAUSED)] != 0;

        let state = if director[dir(DIR_STOPPED)] != 0 {
            UiState::Suspended
        } else if gf(GF_GAME_OVER) {
            UiState::GameOver
        } else if overlay_open {
            UiState::Overlay
        } else if paused {
            UiState::Paused
        } else if !gf(GF_INTERACTION) {
            UiState::InputDisabled
        } else if gf(GF_ALL_STILL) && gf(GF_WAS_STILL) && !gf(GF_NEEDS_CHECK) && !gf(GF_COLLIDING) {
            UiState::Ready
        } else {
            UiState::Animating
        };

        let address = ptr_at(field, (GF_CENTER - GF_BLOCK) as usize);
        let hand = if address == 0 {
            Hand::default()
        } else {
            let atom = &self.memory.read_many(&[(address + BUBBLE_VALUE, 8)])?[0];
            Hand { address, value: u32_at(atom, 0), function: u32_at(atom, 4) }
        };
        let frame = u32_at(director, dir(DIR_TOTAL_FRAMES));
        Ok(Some(Snapshot { state, frame, hand }))
    }

    fn locate(&mut self) -> Result<Option<Objects>> {
        use layout::*;
        let director = self.memory.read_ptr(self.base + DIRECTOR)?;
        if director == 0 {
            return Ok(None);
        }
        let running_scene = self.memory.read_ptr(director + DIR_RUNNING_SCENE)?;
        if running_scene == 0 {
            return Ok(None);
        }
        let children = self.memory.read_many(&[(running_scene + NODE_CHILDREN, 16)])?;
        let children = self.read_vector(ptr_at(&children[0], 0), ptr_at(&children[0], 8))?;
        let ranges: Vec<_> = children.iter().map(|c| (*c, 8)).collect();
        let vtables = self.memory.read_many(&ranges)?;
        let Some(scene_game) = children
            .iter()
            .zip(&vtables)
            .find_map(|(child, v)| self.is_scene_game(ptr_at(v, 0)).then_some(*child))
        else {
            return Ok(None);
        };
        let field = self.memory.read_ptr(scene_game + SCENE_FIELD)?;
        if field == 0 {
            return Ok(None);
        }
        let overlays = self.memory.read_ptr(self.base + OVERLAY_MANAGER)?;
        Ok(Some(Objects { director, overlays, running_scene, scene_game, field }))
    }

    fn is_scene_game(&self, vtable: u64) -> bool {
        layout::SCENE_GAME_VTABLES.iter().any(|v| self.base + v == vtable)
    }

    /// Contents of a `std::vector` of pointers, given its begin and end.
    fn read_vector(&mut self, begin: u64, end: u64) -> Result<Vec<u64>> {
        let bytes = end.saturating_sub(begin) as usize;
        if bytes == 0 {
            return Ok(Vec::new());
        }
        ensure!(bytes % 8 == 0 && bytes <= 64 * 8, "Implausible vector size: {bytes} bytes");
        let data = &self.memory.read_many(&[(begin, bytes)])?[0];
        Ok((0..bytes / 8).map(|i| ptr_at(data, i * 8)).collect())
    }
}

/// `Bubble` value and function -> the numbering used by `ElementType`.
fn to_numeric(value: u32, function: u32) -> i16 {
    match function {
        1 => -1, // Plus
        2 => -2, // Minus
        4 => -4, // Neutrino
        5 => -3, // Dark Plus
        6 => -5, // Luxon
        _ => i16::try_from(value).map_or(0, |v| v.saturating_add(1)),
    }
}

/// Little-endian pointer, without the tag Android 11+ keeps in the top byte.
fn ptr_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()) & 0x00ff_ffff_ffff_ffff
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Find the mapping that starts with our build of libMyGame.so. It may be the
/// extracted .so or, when the app loads it uncompressed, the arm64 split APK.
fn find_library<M: GameMemory>(memory: &mut M, maps: &[String]) -> Result<u64> {
    for line in maps {
        let mut parts = line.split_whitespace();
        let (Some(range), Some(perms)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !perms.starts_with('r') {
            continue;
        }
        let Some(start) = range.split('-').next().and_then(|s| u64::from_str_radix(s, 16).ok())
        else {
            continue;
        };
        // Unreadable or tiny mappings are simply not the library.
        if let Ok(data) = memory.read_many(&[(start, 4), (start + layout::BUILD_ID_ADDR, 20)]) {
            if data[0] == b"\x7fELF" && data[1] == layout::BUILD_ID {
                return Ok(start);
            }
        }
    }
    bail!("libMyGame.so from Atomas 3.2 (604, arm64) is not loaded; other versions need new offsets")
}

/// Reads `/proc/<pid>/mem` through a persistent root shell.
pub struct AdbMemory {
    shell: AdbShell,
    pid: u32,
}

impl GameMemory for AdbMemory {
    fn read_many(&mut self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        // dd works in 8-byte blocks, so widen each range to 8-byte boundaries.
        let mut script = String::new();
        for (address, len) in ranges {
            let first = address / 8;
            let count = (address + *len as u64).div_ceil(8) - first;
            script += &format!(
                "dd if=/proc/{}/mem bs=8 skip={first} count={count} 2>/dev/null | xxd -p; echo =; ",
                self.pid
            );
        }
        let output = self.shell.run(&script)?.concat();
        let chunks: Vec<&str> = output.split('=').collect();
        ranges
            .iter()
            .enumerate()
            .map(|(i, (address, len))| {
                let bytes = decode_hex(chunks.get(i).copied().unwrap_or(""))?;
                let skip = (address % 8) as usize;
                let wanted = bytes.get(skip..skip + len);
                Ok(wanted.with_context(|| format!("Cannot read {len} bytes at {address:#x}"))?.to_vec())
            })
            .collect()
    }
}

fn decode_hex(text: &str) -> Result<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    digits
        .chunks(2)
        .map(|pair| Ok(u8::from_str_radix(std::str::from_utf8(pair)?, 16)?))
        .collect()
}

/// One `adb shell` kept open, so a poll does not pay for a new connection.
struct AdbShell {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl AdbShell {
    const END: &'static str = "__END__";

    fn open(device_serial: &str) -> Result<Self> {
        let mut child = Command::new("adb")
            .args(["-s", device_serial, "shell", "-T"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to start adb shell")?;
        let stdin = child.stdin.take().context("adb shell has no stdin")?;
        let stdout = child.stdout.take().context("adb shell has no stdout")?;
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, stdin, lines })
    }

    fn run(&mut self, script: &str) -> Result<Vec<String>> {
        writeln!(self.stdin, "{script}\necho {}", Self::END).context("adb shell closed")?;
        self.stdin.flush()?;
        let mut output = Vec::new();
        loop {
            let line = self
                .lines
                .recv_timeout(SHELL_TIMEOUT)
                .context("adb shell stopped responding")?;
            let line = line.trim_end();
            if line == Self::END {
                return Ok(output);
            }
            output.push(line.to_string());
        }
    }
}

impl Drop for AdbShell {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::layout::*;
    use super::*;
    use std::collections::{HashMap, VecDeque};

    const BASE: u64 = 0x7000_0000_0000;
    const DIR: u64 = 0x1000;
    const SCENE: u64 = 0x2000;
    const GAME: u64 = 0x3000;
    const FIELD: u64 = 0x4000;
    const OVER: u64 = 0x5000;

    /// Sparse fake memory; `frames` are edits applied one per state read.
    #[derive(Default)]
    struct Fake {
        bytes: HashMap<u64, u8>,
        frames: VecDeque<Vec<(u64, u8)>>,
    }

    impl Fake {
        fn put(&mut self, address: u64, data: &[u8]) {
            for (i, b) in data.iter().enumerate() {
                self.bytes.insert(address + i as u64, *b);
            }
        }
        fn put64(&mut self, address: u64, value: u64) {
            self.put(address, &value.to_le_bytes());
        }
        fn atom(&mut self, address: u64, value: u32, function: u32) {
            self.put(address + BUBBLE_VALUE, &value.to_le_bytes());
            self.put(address + BUBBLE_VALUE + 4, &function.to_le_bytes());
        }

        /// A settled board: H, Plus, C in the ring and Li in the centre.
        fn settled() -> Self {
            let mut m = Self::default();
            m.put64(BASE + DIRECTOR, DIR);
            m.put64(BASE + OVERLAY_MANAGER, OVER);
            m.put64(DIR + DIR_RUNNING_SCENE, SCENE);
            m.put64(SCENE + NODE_CHILDREN, 0x6000);
            m.put64(SCENE + NODE_CHILDREN + 8, 0x6010);
            m.put64(0x6000, 0x6100); // some other child, e.g. the camera
            m.put64(0x6008, 0xb400_0000_0000_0000 | GAME); // tagged pointer
            m.put64(GAME, BASE + SCENE_GAME_VTABLES[0]);
            m.put64(GAME + SCENE_FIELD, FIELD);
            m.put64(FIELD, BASE + GAME_FIELD_VTABLE);
            m.put64(FIELD + GF_RING_BEGIN, 0x7000);
            m.put64(FIELD + GF_RING_END, 0x7018);
            for (i, (value, function)) in [(0, 0), (0, 1), (5, 0)].into_iter().enumerate() {
                let atom = 0x8000 + 0x400 * i as u64;
                m.put64(0x7000 + 8 * i as u64, atom);
                m.atom(atom, value, function);
            }
            m.put64(FIELD + GF_CENTER, 0x9000);
            m.atom(0x9000, 2, 0);
            for flag in [GF_ALL_STILL, GF_WAS_STILL, GF_INTERACTION] {
                m.put(FIELD + flag, &[1]);
            }
            m
        }
    }

    impl GameMemory for Fake {
        fn read_many(&mut self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
            if ranges[0].0 == DIR + DIR_BLOCK {
                let frame = self.bytes.entry(DIR + DIR_TOTAL_FRAMES).or_default();
                *frame = frame.wrapping_add(1);
                for (address, value) in self.frames.pop_front().unwrap_or_default() {
                    self.bytes.insert(address, value);
                }
            }
            Ok(ranges
                .iter()
                .map(|(a, n)| {
                    (0..*n as u64).map(|i| *self.bytes.get(&(a + i)).unwrap_or(&0)).collect()
                })
                .collect())
        }
    }

    fn state_with(edits: &[(u64, u8)]) -> UiState {
        let mut m = Fake::settled();
        for (address, value) in edits {
            m.put(*address, &[*value]);
        }
        GameProbe::new(m, BASE).snapshot().unwrap().state
    }

    #[test]
    fn classifies_every_state() {
        assert_eq!(state_with(&[]), UiState::Ready);
        for busy in [
            (FIELD + GF_ALL_STILL, 0),
            (FIELD + GF_WAS_STILL, 0),
            (FIELD + GF_NEEDS_CHECK, 1),
            (FIELD + GF_COLLIDING, 1),
        ] {
            assert_eq!(state_with(&[busy]), UiState::Animating);
        }
        assert_eq!(state_with(&[(FIELD + GF_INTERACTION, 0)]), UiState::InputDisabled);
        assert_eq!(state_with(&[(FIELD + GF_GAME_OVER, 1)]), UiState::GameOver);
        assert_eq!(state_with(&[(OVER + OVERLAYS + 8, 8)]), UiState::Overlay);
        assert_eq!(state_with(&[(GAME + SCENE_PAUSED, 1)]), UiState::Paused);
        assert_eq!(state_with(&[(DIR + DIR_STOPPED, 1)]), UiState::Suspended);
        assert_eq!(state_with(&[(GAME, 0)]), UiState::NotInGame);
    }

    #[test]
    fn waits_for_animation_and_ignores_a_one_frame_ready() {
        let still = FIELD + GF_ALL_STILL;
        let mut m = Fake::settled();
        // Ready for one frame (a Minus take), then busy, then settled.
        m.frames = VecDeque::from([vec![], vec![(still, 0)], vec![], vec![(still, 1)]]);
        let mut probe = GameProbe::new(m, BASE);
        let snapshot = probe.wait_until_ready(Duration::from_secs(5)).unwrap();
        assert!(snapshot.frame >= 6, "returned too early, at frame {}", snapshot.frame);
    }

    #[test]
    fn stops_waiting_with_the_reason() {
        let mut m = Fake::settled();
        m.put(OVER + OVERLAYS + 8, &[8]);
        let error = GameProbe::new(m, BASE)
            .wait_until_ready(Duration::from_millis(50))
            .unwrap_err();
        assert!(error.to_string().contains("Overlay"), "{error}");
    }

    #[test]
    fn detects_accepted_and_ignored_taps() {
        let timeout = Duration::from_millis(100);
        let mut probe = GameProbe::new(Fake::settled(), BASE);
        let before = probe.snapshot().unwrap();
        assert!(probe.wait_until_tap_registered(&before, timeout).is_err());
        // Converting the held atom to a Plus keeps the object, changes its function.
        probe.memory.atom(0x9000, 0, 1);
        assert!(probe.wait_until_tap_registered(&before, timeout).is_ok());
    }

    #[test]
    fn reads_the_board() {
        let mut probe = GameProbe::new(Fake::settled(), BASE);
        probe.snapshot().unwrap();
        let board = probe.board().unwrap();
        assert_eq!(board, Board { ring: vec![-1, 1, 6], player: Some(3) });
    }
}
