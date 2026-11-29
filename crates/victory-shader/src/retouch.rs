//! Switchable edits of a few of the title's programs, made on their GFX10
//! code before it is translated ([`crate::spill::build`]). All off by
//! default: with none of the switches set no program changes, and the
//! shader cache keys an edited program apart only while its switch is on
//! (`victory_gpu::shader_cache`).
//!
//! Why (`docs/findings-2026-11.md`): without the ray-tracing structure
//! builder the title's rays find nothing, so there is no bounce light. At
//! night and indoors the frame the title's eye adaptation meters is far
//! darker than on the console, the adaptation opens further, and lamps and
//! their coronas clip far above white.
//!
//! - `VICTORY_EXPOSURE_MAX_OPEN=<ev>[,<slope>]` (or `<ev>:<slope>`): how far the title's
//!   auto-exposure may open. `PS_CalculateExposure` writes a 1x1
//!   R32G32B32A32_FLOAT target holding (2^EV, EV, target EV, -); 2^EV is the
//!   multiplier the picture is exposed with (by day EV is about -7 to -12).
//!   Above `<ev>` the exposure value grows only by `<slope>` per stop
//!   (default 0: never above `<ev>`). Edited where the title clamps the value
//!   to its own range, in the three programs that write it (calculate,
//!   reset after a cut, set from the previous), so everything that reads it
//!   (the tone map, the tone curve the same program picks by it, the next
//!   frame's adaptation) sees the same value.
//! - `VICTORY_CORONA_SCALE=<k>`: the title's corona sprites (`PS_corona`
//!   and its two reflection forms) draw `k` times their light (0 to 1).
//! - `VICTORY_GLARE_SCALE=<k>`: the stars of the title's flare mask
//!   (`VS_FlareMaskSingleStar`, `VS_FlareMaskMultiStar`) are drawn `k` times
//!   their size (0 to 1).
//!
//! An edit inserts a few VALU instructions; branches across the place are
//! moved with it. A program with PC-relative code (`s_getpc_b64` and the
//! like, whose constant tables would move) or whose code is not the one
//! expected is left as it is ([`take_outcome`] says why).

use crate::gfx10::{self, Encoding, Instruction};

/// The programs, by the first 16 hex digits of their container's BLAKE3 (as
/// run logs name shaders).
pub const EXPOSURE_CALCULATE: &str = "00fae01469d3945d";
/// `PS_ResetExposure`: the exposure set to its target at once (a cut).
pub const EXPOSURE_RESET: &str = "42ac930cbc57650f";
/// `PS_SetExposurePrevious`: the frame before's exposure kept.
pub const EXPOSURE_PREVIOUS: &str = "8094629282b6e6ef";
/// `PS_corona`, `PS_corona_simple_reflection`, `PS_corona_eye_retroreflection`.
pub const CORONAS: [&str; 3] = ["aa234683ca380edb", "030a7ff7dd829f61", "5afa4ba534cd6ba7"];
/// `VS_FlareMaskSingleStar`.
pub const STAR_SINGLE: &str = "06411d5a37ed0cfa";
/// `VS_FlareMaskMultiStar`.
pub const STAR_MULTI: &str = "64df8c0ffc4ab29d";

/// The exposure's knee ([`Settings::max_open`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Knee {
    /// Exposure value (log2 of the multiplier) above which it is held back.
    pub ev: f32,
    /// How much of each stop above it is kept (0: none).
    pub slope: f32,
}

impl Knee {
    /// The exposure value `ev` becomes (what the inserted code computes).
    pub fn apply(&self, ev: f32) -> f32 {
        ev - (1.0 - self.slope) * (ev - self.ev).max(0.0)
    }
}

/// What the switches ask for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Settings {
    pub max_open: Option<Knee>,
    pub corona: Option<f32>,
    pub glare: Option<f32>,
}

impl Settings {
    /// From the switches' values (unset: `None`).
    pub fn parse(max_open: Option<&str>, corona: Option<&str>, glare: Option<&str>) -> Settings {
        Settings {
            max_open: max_open.and_then(parse_knee),
            corona: corona.and_then(parse_scale),
            glare: glare.and_then(parse_scale),
        }
    }

    /// Whether any edit is asked for.
    pub fn any(&self) -> bool {
        self.max_open.is_some() || self.corona.is_some() || self.glare.is_some()
    }
}

/// `<ev>[,<slope>]` (or `<ev>:<slope>`, which a batch file passes as one
/// argument): a finite exposure value, a slope from 0 to 1 (0 when left
/// out). Anything else: off.
pub fn parse_knee(v: &str) -> Option<Knee> {
    let mut parts = v.split([',', ':']).map(str::trim);
    let ev: f32 = parts.next()?.parse().ok().filter(|e: &f32| e.is_finite())?;
    let slope = match parts.next() {
        None => 0.0,
        Some(s) => s.parse().ok().filter(|s: &f32| (0.0..1.0).contains(s))?,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(Knee { ev, slope })
}

/// A factor from 0 up to (not including) 1; 1, more, or anything else: off.
pub fn parse_scale(v: &str) -> Option<f32> {
    v.trim().parse().ok().filter(|k: &f32| (0.0..1.0).contains(k))
}

/// The switches of this run, read once.
pub fn settings() -> Settings {
    #[cfg(test)]
    if let Some(s) = TEST_SETTINGS.get() {
        return s;
    }
    static S: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok();
        Settings::parse(
            var("VICTORY_EXPOSURE_MAX_OPEN").as_deref(),
            var("VICTORY_CORONA_SCALE").as_deref(),
            var("VICTORY_GLARE_SCALE").as_deref(),
        )
    })
}

#[cfg(test)]
thread_local! {
    /// A test's choice for [`settings`], for its thread only.
    pub(crate) static TEST_SETTINGS: std::cell::Cell<Option<Settings>> = const { std::cell::Cell::new(None) };
}

/// One edit of one program.
#[derive(Clone, Debug, PartialEq)]
enum Edit {
    /// The exposure value in `value` held back by `knee`, right after the
    /// instruction `anchor` (or right before it), where `temp` is free (the
    /// next instruction writes it). `next`: the instruction that must follow
    /// the place.
    Exposure { anchor: &'static [u32], after: bool, next: Option<&'static [u32]>, value: u8, temp: u8, knee: Knee },
    /// The value in `reg` scaled by `k` right after `anchor`.
    Scale { anchor: &'static [u32], reg: u8, k: f32 },
    /// The colour the program exports to its first target scaled by `k`.
    Colour { k: f32 },
}

/// The edit `settings` ask for in the program `hash` names, and what to
/// key its translation by.
fn plan(hash: &str, settings: &Settings) -> Option<(&'static str, Edit, String)> {
    let is = |known: &str| !hash.is_empty() && hash.to_ascii_lowercase().starts_with(known);
    if let Some(knee) = settings.max_open {
        let tag = format!("VICTORY_EXPOSURE_MAX_OPEN={},{}", knee.ev, knee.slope);
        // `v_med3_f32 v10, v4, s24, s25` (the title's own range), then
        // `v_exp_f32 v11, v10`.
        if is(EXPOSURE_CALCULATE) {
            let edit = Edit::Exposure {
                anchor: &[0xD557_000A, 0x0064_3104],
                after: true,
                next: Some(&[0x7E16_4B0A]),
                value: 10,
                temp: 11,
                knee,
            };
            return Some(("PS_CalculateExposure", edit, tag));
        }
        // `v_med3_f32 v0, v0, s24, s25`, then `v_exp_f32 v10, v0`.
        if is(EXPOSURE_RESET) {
            let edit = Edit::Exposure {
                anchor: &[0xD557_0000, 0x0064_3100],
                after: true,
                next: Some(&[0x7E14_4B00]),
                value: 0,
                temp: 10,
                knee,
            };
            return Some(("PS_ResetExposure", edit, tag));
        }
        // The frame before's value (read, not clamped): before `v_exp_f32 v10, v0`.
        if is(EXPOSURE_PREVIOUS) {
            let edit = Edit::Exposure { anchor: &[0x7E14_4B00], after: false, next: None, value: 0, temp: 10, knee };
            return Some(("PS_SetExposurePrevious", edit, tag));
        }
    }
    if let Some(k) = settings.corona
        && CORONAS.iter().any(|c| is(c))
    {
        return Some(("PS_corona", Edit::Colour { k }, format!("VICTORY_CORONA_SCALE={k}")));
    }
    if let Some(k) = settings.glare {
        let tag = format!("VICTORY_GLARE_SCALE={k}");
        // The star's size: `v_fmac_f32 v9, lit(1.75), s18` (half the
        // diagonal of the bright box plus the title's margin).
        if is(STAR_SINGLE) {
            let edit = Edit::Scale { anchor: &[0xD52B_0009, 0x0000_24FF, 0x3FE0_0000], reg: 9, k };
            return Some(("VS_FlareMaskSingleStar", edit, tag));
        }
        // `v_fmac_f32 v11, lit(1.75), s0`.
        if is(STAR_MULTI) {
            let edit = Edit::Scale { anchor: &[0xD52B_000B, 0x0000_00FF, 0x3FE0_0000], reg: 11, k };
            return Some(("VS_FlareMaskMultiStar", edit, tag));
        }
    }
    None
}

/// What to key the translation of the program `hash` names by, while one
/// of the switches edits it; `None` for every other program.
pub fn key(hash: &str) -> Option<String> {
    plan(hash, &settings()).map(|(_, _, tag)| tag)
}

/// What [`apply`] did to the last program translated on this thread: the
/// program's name and the edit, or why it was left as it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub program: &'static str,
    pub edit: String,
    pub refused: Option<&'static str>,
}

thread_local! {
    static OUTCOME: std::cell::RefCell<Option<Outcome>> = const { std::cell::RefCell::new(None) };
}

/// The outcome of the last edit on this thread, taken (for the log).
pub fn take_outcome() -> Option<Outcome> {
    OUTCOME.with(|o| o.borrow_mut().take())
}

/// `code` (a program's code as the hardware runs it) with the edit the
/// switches ask for in the program being translated on this thread
/// (`emit::with_program`); as it is when there is none, or when the edit
/// does not fit the code.
pub fn apply(code: Vec<u8>) -> Vec<u8> {
    let settings = settings();
    if !settings.any() {
        return code;
    }
    let hash = crate::emit::program_being_translated();
    let Some((program, edit, tag)) = plan(&hash, &settings) else {
        return code;
    };
    let (code, refused) = match rewrite(&code, &edit) {
        Ok(edited) => (edited, None),
        Err(why) => (code, Some(why)),
    };
    OUTCOME.with(|o| *o.borrow_mut() = Some(Outcome { program, edit: tag, refused }));
    code
}

// VOP2 opcodes (GFX10).
const V_ADD_F32: u32 = 0x03;
const V_MUL_F32: u32 = 0x08;
const V_MAX_F32: u32 = 0x10;
const V_FMAC_F32: u32 = 0x2B;
/// The source field's code for a literal dword after the instruction.
const LITERAL: u32 = 0xFF;
/// The source field's code for the inline constant 0.
const ZERO: u32 = 0x80;

/// `op vdst, src0, vsrc1` (VOP2) with `src0` a source code.
fn vop2(op: u32, vdst: u8, src0: u32, vsrc1: u8) -> u32 {
    (op << 25) | (u32::from(vdst) << 17) | (u32::from(vsrc1) << 9) | src0
}

/// `op vdst, lit(literal), vsrc1` (VOP2 and its literal).
fn vop2_lit(op: u32, vdst: u8, literal: f32, vsrc1: u8) -> [u32; 2] {
    [vop2(op, vdst, LITERAL, vsrc1), literal.to_bits()]
}

/// `value = value - (1 - slope) * max(value - ev, 0)`, through `temp`.
fn knee_words(value: u8, temp: u8, knee: Knee) -> Vec<u32> {
    let mut w = Vec::with_capacity(6);
    w.extend(vop2_lit(V_ADD_F32, temp, -knee.ev, value));
    w.push(vop2(V_MAX_F32, temp, ZERO, temp));
    w.extend(vop2_lit(V_FMAC_F32, value, -(1.0 - knee.slope), temp));
    w
}

/// `reg = k * reg`.
fn scale_words(reg: u8, k: f32) -> [u32; 2] {
    vop2_lit(V_MUL_F32, reg, k, reg)
}

/// `code` with `edit` made.
fn rewrite(code: &[u8], edit: &Edit) -> Result<Vec<u8>, &'static str> {
    let list = gfx10::decode(code).map_err(|_| "code that does not decode")?;
    let unique = |anchor: &[u32]| -> Result<&Instruction, &'static str> {
        let mut found = list.iter().filter(|i| i.words == anchor);
        let first = found.next().ok_or("the expected instruction is not there")?;
        if found.next().is_some() {
            return Err("the expected instruction is there more than once");
        }
        Ok(first)
    };
    let end = |i: &Instruction| i.offset + 4 * i.words.len();
    let (at, words) = match edit {
        Edit::Exposure { anchor, after, next, value, temp, knee } => {
            let found = unique(anchor)?;
            let at = if *after { end(found) } else { found.offset };
            if let Some(next) = next
                && list.iter().find(|i| i.offset == at).is_none_or(|i| i.words != *next)
            {
                return Err("the expected instruction does not follow");
            }
            (at, knee_words(*value, *temp, *knee))
        }
        Edit::Scale { anchor, reg, k } => (end(unique(anchor)?), scale_words(*reg, *k).to_vec()),
        Edit::Colour { k } => {
            // The export to the first colour target, uncompressed (the code as
            // patched for the target's 32-bit format).
            let mut exports = list.iter().filter(|i| {
                i.encoding == Encoding::Exp && (i.words[0] >> 4) & 0x3F == 0 && i.words[0] & (1 << 10) == 0
            });
            let export = exports.next().ok_or("no export to the first target")?;
            if exports.next().is_some() {
                return Err("more than one export to the first target");
            }
            let mut regs: Vec<u8> = Vec::new();
            for lane in 0..3 {
                if export.words[0] & (1 << lane) != 0 {
                    let reg = (export.words[1] >> (8 * lane)) as u8;
                    if !regs.contains(&reg) {
                        regs.push(reg);
                    }
                }
            }
            if regs.is_empty() {
                return Err("an export without colour");
            }
            (export.offset, regs.iter().flat_map(|&r| scale_words(r, *k)).collect())
        }
    };
    insert(code, &list, at, &words)
}

/// `words` put into `code` at byte `at`, the branches of `list` (its
/// decoded instructions) moved with what moves.
fn insert(code: &[u8], list: &[Instruction], at: usize, words: &[u32]) -> Result<Vec<u8>, &'static str> {
    let moved = 4 * words.len();
    let mut code = code.to_vec();
    for inst in list {
        let name = inst.name().unwrap_or("");
        match inst.encoding {
            Encoding::Sop1 if matches!(name, "s_getpc_b64" | "s_setpc_b64" | "s_swappc_b64") => {
                return Err("code that reads the program counter");
            }
            Encoding::Sopk if name == "s_call_b64" => return Err("code that reads the program counter"),
            Encoding::Sopp if name == "s_branch" || name.starts_with("s_cbranch_") => {
                let next = inst.offset + 4 * inst.words.len();
                let target = next as i64 + 4 * i64::from(inst.words[0] as u16 as i16);
                let target = usize::try_from(target).map_err(|_| "a branch before the code")?;
                if target == at {
                    return Err("a branch lands where the edit goes");
                }
                let shift = |x: usize| if x >= at { x + moved } else { x };
                let new_next = if inst.offset >= at { next + moved } else { next };
                let delta = (shift(target) as i64 - new_next as i64) / 4;
                let simm = i16::try_from(delta).map_err(|_| "a branch out of reach")?;
                let w = (inst.words[0] & 0xFFFF_0000) | u32::from(simm as u16);
                code[inst.offset..inst.offset + 4].copy_from_slice(&w.to_le_bytes());
            }
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(code.len() + moved);
    out.extend_from_slice(&code[..at]);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out.extend_from_slice(&code[at..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn texts(code: &[u8]) -> Vec<String> {
        gfx10::decode(code).unwrap().iter().map(|i| i.text(false)).collect()
    }

    /// A hand-written program of the exposure's shape (not the title's
    /// code): a branch over the place, the clamp, the exponent, the export.
    fn exposure_like() -> Vec<u32> {
        vec![
            0xBF06_8000, // s_cmp_eq_u32 s0, 0
            0xBF85_0001, // s_cbranch_scc1 +1 (over the move)
            0x7E00_0280, // v_mov_b32 v0, 0
            0xD557_000A, 0x0064_3104, // v_med3_f32 v10, v4, s24, s25
            0x7E16_4B0A, // v_exp_f32 v11, v10
            0xBF85_0001, // s_cbranch_scc1 +1 (after the place, across nothing)
            0xBF80_0000, // s_nop
            0xF800_180F, 0x0100_0A0B, // exp mrt0 v11, v10, v0, v1 done vm
            0xBF81_0000, // s_endpgm
        ]
    }

    #[test]
    fn switches_parse() {
        assert_eq!(parse_knee("-1"), Some(Knee { ev: -1.0, slope: 0.0 }));
        assert_eq!(parse_knee(" -1 , 0.5 "), Some(Knee { ev: -1.0, slope: 0.5 }));
        assert_eq!(parse_knee("-1:0.5"), Some(Knee { ev: -1.0, slope: 0.5 }));
        assert_eq!(parse_knee("1,1"), None, "a slope of 1 is no knee");
        assert_eq!(parse_knee("1,-0.1"), None);
        assert_eq!(parse_knee("x"), None);
        assert_eq!(parse_knee("1,0.5,2"), None);
        assert_eq!(parse_knee("inf"), None);
        assert_eq!(parse_scale("0.5"), Some(0.5));
        assert_eq!(parse_scale("0"), Some(0.0));
        assert_eq!(parse_scale("1"), None, "1 leaves the program as it is");
        assert_eq!(parse_scale("2"), None);
        assert_eq!(parse_scale("-0.5"), None);
        assert!(!Settings::parse(None, None, None).any());
        assert!(!Settings::parse(Some("x"), Some("1"), Some("")).any());
        assert!(Settings::parse(None, None, Some("0.3")).any());
    }

    #[test]
    fn knee_math() {
        let k = Knee { ev: -1.0, slope: 0.5 };
        assert_eq!(k.apply(-10.0), -10.0, "by day nothing changes");
        assert_eq!(k.apply(-1.0), -1.0);
        assert_eq!(k.apply(1.0), 0.0, "two stops above keep one");
        let hard = Knee { ev: 0.0, slope: 0.0 };
        assert_eq!(hard.apply(3.0), 0.0);
        assert_eq!(hard.apply(-3.0), -3.0);
    }

    #[test]
    fn inserted_words_decode_as_meant() {
        let knee = Knee { ev: -1.5, slope: 0.25 };
        let mut w = knee_words(10, 11, knee);
        w.extend(scale_words(9, 0.5));
        w.push(0xBF81_0000);
        let list = gfx10::decode(&bytes(&w)).unwrap();
        let names: Vec<_> = list.iter().map(|i| i.name().unwrap_or("?")).collect();
        assert_eq!(names, ["v_add_f32", "v_max_f32", "v_fmac_f32", "v_mul_f32", "s_endpgm"]);
        assert_eq!(list[0].words, [vop2(V_ADD_F32, 11, LITERAL, 10), 1.5f32.to_bits()]);
        assert_eq!(list[2].words[1], (-0.75f32).to_bits());
        // Fields: destination and the VGPR source.
        let t = list.iter().map(|i| i.text(false)).collect::<Vec<_>>();
        assert!(t[0].contains("v11") && t[0].contains("v10"), "{}", t[0]);
        assert!(t[1].contains("v11") && t[1].contains('0'), "{}", t[1]);
        assert!(t[2].contains("v10") && t[2].contains("v11"), "{}", t[2]);
        assert!(t[3].contains("v9"), "{}", t[3]);
        // The same encoding as the title's own `v_add_f32 v4, s4, v0` and
        // `v_max_f32 v3, 0, v3` (taken from the ISA reference's layout).
        assert_eq!(vop2(V_ADD_F32, 4, 4, 0), 0x0608_0004);
        assert_eq!(vop2(V_MAX_F32, 3, ZERO, 3), 0x2006_0680);
    }

    #[test]
    fn exposure_edit_moves_branches_and_builds() {
        let code = bytes(&exposure_like());
        let knee = Knee { ev: 0.0, slope: 0.0 };
        let (_, edit, tag) = plan("00fae01469d3945d0000", &Settings { max_open: Some(knee), ..Default::default() }).unwrap();
        assert_eq!(tag, "VICTORY_EXPOSURE_MAX_OPEN=0,0");
        let edited = rewrite(&code, &edit).unwrap();
        assert_eq!(edited.len(), code.len() + 20);
        let t = texts(&edited);
        let at = t.iter().position(|s| s.starts_with("v_med3_f32")).unwrap();
        assert!(t[at + 1].starts_with("v_add_f32"), "{t:?}");
        assert!(t[at + 2].starts_with("v_max_f32"), "{t:?}");
        assert!(t[at + 3].starts_with("v_fmac_f32"), "{t:?}");
        assert!(t[at + 4].starts_with("v_exp_f32"), "{t:?}");
        // The first branch still skips only the move; the one after the
        // place keeps its offset.
        let list = gfx10::decode(&edited).unwrap();
        assert_eq!(list[1].words[0] & 0xFFFF, 1);
        let late = list.iter().filter(|i| i.name() == Some("s_cbranch_scc1")).nth(1).unwrap();
        assert_eq!(late.words[0] & 0xFFFF, 1);
        crate::ir::build(&edited, false, 16).unwrap();
    }

    #[test]
    fn a_branch_across_the_place_is_moved() {
        // A conditional branch over the clamp to the export.
        let words = [
            0xBF85_0003, // s_cbranch_scc1 +3 -> the export
            0xD557_000A, 0x0064_3104,
            0x7E16_4B0A,
            0xF800_180F, 0x0100_0A0B,
            0xBF81_0000,
        ];
        let knee = Knee { ev: 0.0, slope: 0.5 };
        let edit = Edit::Exposure { anchor: &[0xD557_000A, 0x0064_3104], after: true, next: Some(&[0x7E16_4B0A]), value: 10, temp: 11, knee };
        let edited = rewrite(&bytes(&words), &edit).unwrap();
        let list = gfx10::decode(&edited).unwrap();
        assert_eq!(list[0].words[0] & 0xFFFF, 3 + 5, "the branch reaches the export past the 5 new words");
        let export = list.iter().find(|i| i.encoding == Encoding::Exp).unwrap();
        assert_eq!(export.offset, 4 + 4 * 8);
    }

    #[test]
    fn refusals() {
        let knee = Knee { ev: 0.0, slope: 0.0 };
        let edit = Edit::Exposure { anchor: &[0xD557_000A, 0x0064_3104], after: true, next: Some(&[0x7E16_4B0A]), value: 10, temp: 11, knee };
        // Not the expected code.
        let other = bytes(&[0x7E00_0280, 0xBF81_0000]);
        assert_eq!(rewrite(&other, &edit), Err("the expected instruction is not there"));
        // The wrong instruction after the place.
        let wrong_next = bytes(&[0xD557_000A, 0x0064_3104, 0x7E00_0280, 0xBF81_0000]);
        assert_eq!(rewrite(&wrong_next, &edit), Err("the expected instruction does not follow"));
        // PC-relative code: `s_getpc_b64 s[0:1]`.
        let getpc = bytes(&[0xBE80_1F00, 0xD557_000A, 0x0064_3104, 0x7E16_4B0A, 0xBF81_0000]);
        assert_eq!(rewrite(&getpc, &edit), Err("code that reads the program counter"));
        // A branch to the very place.
        let to_place = bytes(&[0xBF85_0002, 0xD557_000A, 0x0064_3104, 0x7E16_4B0A, 0xBF81_0000]);
        assert_eq!(rewrite(&to_place, &edit), Err("a branch lands where the edit goes"));
    }

    #[test]
    fn colour_export_is_scaled() {
        let words = [
            0xBF80_0000,
            0xF800_180F, 0x0504_0302, // exp mrt0 v2, v3, v4, v5 done vm
            0xBF81_0000,
        ];
        let edited = rewrite(&bytes(&words), &Edit::Colour { k: 0.5 }).unwrap();
        let t = texts(&edited);
        assert_eq!(t.iter().filter(|s| s.starts_with("v_mul_f32")).count(), 3, "{t:?}");
        assert!(t[1].contains("v2") && t[2].contains("v3") && t[3].contains("v4"), "{t:?}");
        // Alpha (v5) is left alone.
        assert!(!t.iter().any(|s| s.starts_with("v_mul_f32") && s.contains("v5")), "{t:?}");
        // Compressed exports (not patched) are not taken.
        let compressed = bytes(&[0xF800_1C0F, 0x0000_0100, 0xBF81_0000]);
        assert_eq!(rewrite(&compressed, &Edit::Colour { k: 0.5 }), Err("no export to the first target"));
    }

    #[test]
    fn only_known_programs_and_switches_plan() {
        let none = Settings::default();
        assert!(plan(EXPOSURE_CALCULATE, &none).is_none());
        let s = Settings { max_open: Some(Knee { ev: 0.0, slope: 0.0 }), corona: Some(0.5), glare: Some(0.25) };
        assert!(plan("0123456789abcdef", &s).is_none());
        assert!(plan("", &s).is_none());
        assert_eq!(plan(EXPOSURE_RESET, &s).unwrap().0, "PS_ResetExposure");
        assert_eq!(plan(EXPOSURE_PREVIOUS, &s).unwrap().0, "PS_SetExposurePrevious");
        assert_eq!(plan(&CORONAS[2].to_ascii_uppercase(), &s).unwrap().2, "VICTORY_CORONA_SCALE=0.5");
        assert_eq!(plan(STAR_MULTI, &s).unwrap().2, "VICTORY_GLARE_SCALE=0.25");
        // The exposure switch does not touch the coronas and the other way round.
        let corona_only = Settings { corona: Some(0.5), ..Default::default() };
        assert!(plan(EXPOSURE_CALCULATE, &corona_only).is_none());
        assert!(plan(CORONAS[0], &Settings { max_open: s.max_open, ..Default::default() }).is_none());
    }

    #[test]
    fn apply_leaves_code_alone_without_switches() {
        TEST_SETTINGS.set(Some(Settings::default()));
        let code = bytes(&exposure_like());
        let out = crate::emit::with_program("00fae01469d3945d", || apply(code.clone()));
        assert_eq!(out, code);
        assert_eq!(take_outcome(), None);
        TEST_SETTINGS.set(Some(Settings { max_open: Some(Knee { ev: 0.0, slope: 0.0 }), ..Default::default() }));
        let out = crate::emit::with_program("00fae01469d3945d", || apply(code.clone()));
        assert_eq!(out.len(), code.len() + 20);
        let o = take_outcome().unwrap();
        assert_eq!((o.program, o.refused), ("PS_CalculateExposure", None));
        // Another program: untouched, no outcome.
        let out = crate::emit::with_program("ffffffffffffffff", || apply(code.clone()));
        assert_eq!(out, code);
        assert_eq!(take_outcome(), None);
        TEST_SETTINGS.set(None);
    }
}
