//! Specialized Latin-1 and UTF-16 execution over `FastProgram` and `SearchPlan`,
//! with portable Safe Rust SWAR literal and first-set prefilters.

use core::ops::Range;

use crate::CompiledRegExp;
use crate::compiler::search::{ExactLiteral, FastPlan, FirstFast, FirstSet, RequiredLiteral};
use crate::executor::{
    AttemptState, ControlFrame, ControlKind, ExecError, ExecutionStop, INTERRUPT_POLL_INTERVAL,
    Poller, ProgramError, REQUIRED_PREFILTER_DELAY, RegisterValue, ScratchCache,
    advance_string_index, is_line_terminator, is_space, is_word, match_back_reference,
    match_backward_back_reference, normalize_start, poll_interrupt, previous_character,
    range_contains, read_character, read_previous_character,
};
use crate::fast::{
    FastClassRepeat, FastProgram, FollowStop, OP_ANY, OP_BACKREF, OP_BITMAP, OP_BYTE_DISPATCH,
    OP_CAPTURE_CLASS_REPEAT, OP_CHAR, OP_CHECK_ADVANCE, OP_CLASS_REPEAT, OP_DOT, OP_JUMP,
    OP_JUMP_IF_NOT_BITMAP, OP_JUMP_IF_NOT_BYTE, OP_LINE_END, OP_LINE_START, OP_LITERAL_ASCII_I,
    OP_LITERAL_LATIN1, OP_LITERAL_UTF16, OP_LOOKAHEAD, OP_LOOKAHEAD_END, OP_LOOP, OP_MATCH,
    OP_PREV, OP_RANGE, OP_RESET_CAPTURES, OP_SAVE_END, OP_SAVE_POSITION, OP_SAVE_START,
    OP_SET_REGISTER, OP_SPACE, OP_SPLIT, OP_SPLIT_JUMP, OP_SPLIT_NEXT, OP_WORD_BOUNDARY,
};
use crate::flags::RegExpFlags;
use crate::unicode::case::regexp_canonicalize as canonicalize;

type FastPoller<'a> = Poller<'a, dyn FnMut() -> Result<u32, ExecutionStop> + 'a>;

#[inline(always)]
fn bitmap_contains(bits: &[u64; 4], byte: u8) -> bool {
    (bits[(byte >> 6) as usize] >> (byte & 63)) & 1 != 0
}

// ---- Deterministic portable Safe Rust 8/16-byte SWAR search primitives ----

const SWAR_LO: u64 = 0x0101_0101_0101_0101;
const SWAR_HI: u64 = 0x8080_8080_8080_8080;
const SWAR16_LO: u64 = 0x0001_0001_0001_0001;
const SWAR16_HI: u64 = 0x8000_8000_8000_8000;

#[inline(always)]
const fn swar_zero_bytes(x: u64) -> u64 {
    x.wrapping_sub(SWAR_LO) & !x & SWAR_HI
}

#[inline(always)]
const fn swar_zero_u16s(x: u64) -> u64 {
    x.wrapping_sub(SWAR16_LO) & !x & SWAR16_HI
}

#[inline(always)]
const fn load_u64_le(s: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        s[off],
        s[off + 1],
        s[off + 2],
        s[off + 3],
        s[off + 4],
        s[off + 5],
        s[off + 6],
        s[off + 7],
    ])
}

#[inline(always)]
fn pack4_u16(s: &[u16], off: usize) -> u64 {
    u64::from(s[off])
        | (u64::from(s[off + 1]) << 16)
        | (u64::from(s[off + 2]) << 32)
        | (u64::from(s[off + 3]) << 48)
}

#[inline(always)]
fn eq_middle_u8(haystack: &[u8], needle: &[u8]) -> bool {
    let len = needle.len();
    debug_assert!(len >= 2 && haystack.len() == len);
    match len {
        2 => true,
        3 => haystack[1] == needle[1],
        4 => haystack[1] == needle[1] && haystack[2] == needle[2],
        5..=8 => {
            let mut i = 1;
            while i < len - 1 {
                if haystack[i] != needle[i] {
                    return false;
                }
                i += 1;
            }
            true
        }
        _ => haystack[1..len - 1] == needle[1..len - 1],
    }
}

#[inline]
pub(crate) fn memchr1_u8(haystack: &[u8], needle: u8) -> Option<usize> {
    let pat = u64::from(needle) * SWAR_LO;
    let mut offset = 0;
    let (chunks16, tail) = haystack.as_chunks::<16>();
    for chunk in chunks16 {
        let m0 = swar_zero_bytes(load_u64_le(chunk, 0) ^ pat);
        let m1 = swar_zero_bytes(load_u64_le(chunk, 8) ^ pat);
        if (m0 | m1) != 0 {
            if m0 != 0 {
                return Some(offset + ((m0.trailing_zeros() as usize) >> 3));
            }
            return Some(offset + 8 + ((m1.trailing_zeros() as usize) >> 3));
        }
        offset += 16;
    }
    let (chunks8, rem) = tail.as_chunks::<8>();
    for chunk in chunks8 {
        let m = swar_zero_bytes(u64::from_le_bytes(*chunk) ^ pat);
        if m != 0 {
            return Some(offset + ((m.trailing_zeros() as usize) >> 3));
        }
        offset += 8;
    }
    for (i, &b) in rem.iter().enumerate() {
        if b == needle {
            return Some(offset + i);
        }
    }
    None
}

#[inline]
pub(crate) fn memchr2_u8(haystack: &[u8], b1: u8, b2: u8) -> Option<usize> {
    let pat1 = u64::from(b1) * SWAR_LO;
    let pat2 = u64::from(b2) * SWAR_LO;
    let mut offset = 0;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let w = u64::from_le_bytes(*chunk);
        let m = swar_zero_bytes(w ^ pat1) | swar_zero_bytes(w ^ pat2);
        if m != 0 {
            return Some(offset + ((m.trailing_zeros() as usize) >> 3));
        }
        offset += 8;
    }
    for (i, &b) in rem.iter().enumerate() {
        if b == b1 || b == b2 {
            return Some(offset + i);
        }
    }
    None
}

#[inline]
pub(crate) fn memchr3_u8(haystack: &[u8], b1: u8, b2: u8, b3: u8) -> Option<usize> {
    let pat1 = u64::from(b1) * SWAR_LO;
    let pat2 = u64::from(b2) * SWAR_LO;
    let pat3 = u64::from(b3) * SWAR_LO;
    let mut offset = 0;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for chunk in chunks {
        let w = u64::from_le_bytes(*chunk);
        let m = swar_zero_bytes(w ^ pat1) | swar_zero_bytes(w ^ pat2) | swar_zero_bytes(w ^ pat3);
        if m != 0 {
            return Some(offset + ((m.trailing_zeros() as usize) >> 3));
        }
        offset += 8;
    }
    for (i, &b) in rem.iter().enumerate() {
        if b == b1 || b == b2 || b == b3 {
            return Some(offset + i);
        }
    }
    None
}

#[inline]
pub(crate) fn memchr_range_u8(haystack: &[u8], lo: u8, hi: u8) -> Option<usize> {
    let span = hi - lo;
    let mut offset = 0;
    let (chunks, rem) = haystack.as_chunks::<16>();
    for chunk in chunks {
        let mut hit = false;
        for &b in chunk {
            hit |= b.wrapping_sub(lo) <= span;
        }
        if hit {
            for (i, &b) in chunk.iter().enumerate() {
                if b.wrapping_sub(lo) <= span {
                    return Some(offset + i);
                }
            }
        }
        offset += 16;
    }
    for (i, &b) in rem.iter().enumerate() {
        if b.wrapping_sub(lo) <= span {
            return Some(offset + i);
        }
    }
    None
}

#[inline]
fn memchr1_u16(haystack: &[u16], needle: u16) -> Option<usize> {
    let pat = u64::from(needle) * SWAR16_LO;
    let mut offset = 0;
    let (chunks8, tail) = haystack.as_chunks::<8>();
    for chunk in chunks8 {
        let m0 = swar_zero_u16s(pack4_u16(chunk, 0) ^ pat);
        let m1 = swar_zero_u16s(pack4_u16(chunk, 4) ^ pat);
        if (m0 | m1) != 0 {
            if m0 != 0 {
                return Some(offset + ((m0.trailing_zeros() as usize) >> 4));
            }
            return Some(offset + 4 + ((m1.trailing_zeros() as usize) >> 4));
        }
        offset += 8;
    }
    for (i, &u) in tail.iter().enumerate() {
        if u == needle {
            return Some(offset + i);
        }
    }
    None
}

#[inline(always)]
fn eq_ascii_i_u8(haystack: &[u8], lower_needle: &[u8]) -> bool {
    debug_assert_eq!(haystack.len(), lower_needle.len());
    for (&h, &n) in haystack.iter().zip(lower_needle.iter()) {
        if h.to_ascii_lowercase() != n {
            return false;
        }
    }
    true
}

#[inline(always)]
fn eq_ascii_i_u16(haystack: &[u16], lower_needle: &[u16], has_ks_unicode: bool) -> bool {
    debug_assert_eq!(haystack.len(), lower_needle.len());
    if !has_ks_unicode {
        for (&h, &n) in haystack.iter().zip(lower_needle.iter()) {
            if h >= 128 || u16::from((h as u8).to_ascii_lowercase()) != n {
                return false;
            }
        }
        true
    } else {
        for (&h, &n) in haystack.iter().zip(lower_needle.iter()) {
            let folded = if h < 128 {
                u16::from((h as u8).to_ascii_lowercase())
            } else {
                canonicalize(u32::from(h), true) as u16
            };
            if folded != n {
                return false;
            }
        }
        true
    }
}

/// Fast unpolled exact Latin-1 literal search using 16-byte branchless 2-byte SWAR.
#[inline]
pub(crate) fn find_literal_latin1_unpolled(
    input: &[u8],
    needle: &[u8],
    start: usize,
    last_start: usize,
) -> Option<usize> {
    let len = needle.len();
    if len == 0 {
        return Some(start);
    }
    if len > input.len().saturating_sub(start) {
        return None;
    }
    let last_start = last_start.min(input.len() - len);
    if start > last_start {
        return None;
    }
    let first = needle[0];
    let end = last_start + 1;
    if len == 1 {
        return memchr1_u8(&input[start..end], first).map(|off| start + off);
    }
    let last_off = len - 1;
    let last = needle[last_off];
    let pat0 = u64::from(first) * SWAR_LO;
    let pat1 = u64::from(last) * SWAR_LO;
    let span = end - start;
    let full16 = span & !15;
    let (chunks0, _) = input[start..start + full16].as_chunks::<16>();
    let (chunks1, _) = input[start + last_off..start + last_off + full16].as_chunks::<16>();
    let mut p = start;
    for (c0, c1) in chunks0.iter().zip(chunks1.iter()) {
        let ma =
            swar_zero_bytes(load_u64_le(c0, 0) ^ pat0) & swar_zero_bytes(load_u64_le(c1, 0) ^ pat1);
        let mb =
            swar_zero_bytes(load_u64_le(c0, 8) ^ pat0) & swar_zero_bytes(load_u64_le(c1, 8) ^ pat1);
        if (ma | mb) != 0 {
            let mut m = ma;
            while m != 0 {
                let lane = (m.trailing_zeros() as usize) >> 3;
                let cand = p + lane;
                if input[cand] == first
                    && input[cand + last_off] == last
                    && eq_middle_u8(&input[cand..cand + len], needle)
                {
                    return Some(cand);
                }
                m &= m - 1;
            }
            let mut m = mb;
            while m != 0 {
                let lane = (m.trailing_zeros() as usize) >> 3;
                let cand = p + 8 + lane;
                if input[cand] == first
                    && input[cand + last_off] == last
                    && eq_middle_u8(&input[cand..cand + len], needle)
                {
                    return Some(cand);
                }
                m &= m - 1;
            }
        }
        p += 16;
    }
    if end - p >= 8 {
        let mut m = swar_zero_bytes(load_u64_le(input, p) ^ pat0)
            & swar_zero_bytes(load_u64_le(input, p + last_off) ^ pat1);
        while m != 0 {
            let lane = (m.trailing_zeros() as usize) >> 3;
            let cand = p + lane;
            if input[cand] == first
                && input[cand + last_off] == last
                && eq_middle_u8(&input[cand..cand + len], needle)
            {
                return Some(cand);
            }
            m &= m - 1;
        }
        p += 8;
    }
    while p < end {
        if input[p] == first
            && input[p + last_off] == last
            && eq_middle_u8(&input[p..p + len], needle)
        {
            return Some(p);
        }
        p += 1;
    }
    None
}

/// Fast unpolled case-insensitive ASCII literal search in Latin-1 `input` using
/// 16-byte branchless 2-byte SWAR.
#[inline]
pub(crate) fn find_literal_latin1_ascii_i_unpolled(
    input: &[u8],
    lower_needle: &[u8],
    start: usize,
    last_start: usize,
) -> Option<usize> {
    let len = lower_needle.len();
    if len == 0 {
        return Some(start);
    }
    if len > input.len().saturating_sub(start) {
        return None;
    }
    let last_start = last_start.min(input.len() - len);
    if start > last_start {
        return None;
    }
    let first = lower_needle[0];
    let first_mask: u8 = if first.is_ascii_lowercase() { 0x20 } else { 0 };
    let end = last_start + 1;
    if len == 1 {
        return if first_mask != 0 {
            memchr2_u8(&input[start..end], first, first ^ first_mask)
        } else {
            memchr1_u8(&input[start..end], first)
        }
        .map(|off| start + off);
    }
    let last_off = len - 1;
    let last = lower_needle[last_off];
    let last_mask: u8 = if last.is_ascii_lowercase() { 0x20 } else { 0 };
    let pat0 = u64::from(first) * SWAR_LO;
    let pat1 = u64::from(last) * SWAR_LO;
    let msk0 = u64::from(first_mask) * SWAR_LO;
    let msk1 = u64::from(last_mask) * SWAR_LO;
    let span = end - start;
    let full16 = span & !15;
    let (chunks0, _) = input[start..start + full16].as_chunks::<16>();
    let (chunks1, _) = input[start + last_off..start + last_off + full16].as_chunks::<16>();
    let mut p = start;
    for (c0, c1) in chunks0.iter().zip(chunks1.iter()) {
        let ma = swar_zero_bytes((load_u64_le(c0, 0) | msk0) ^ pat0)
            & swar_zero_bytes((load_u64_le(c1, 0) | msk1) ^ pat1);
        let mb = swar_zero_bytes((load_u64_le(c0, 8) | msk0) ^ pat0)
            & swar_zero_bytes((load_u64_le(c1, 8) | msk1) ^ pat1);
        if (ma | mb) != 0 {
            let mut m = ma;
            while m != 0 {
                let lane = (m.trailing_zeros() as usize) >> 3;
                let cand = p + lane;
                if (input[cand] | first_mask) == first
                    && (input[cand + last_off] | last_mask) == last
                    && (len == 2
                        || eq_ascii_i_u8(
                            &input[cand + 1..cand + last_off],
                            &lower_needle[1..last_off],
                        ))
                {
                    return Some(cand);
                }
                m &= m - 1;
            }
            let mut m = mb;
            while m != 0 {
                let lane = (m.trailing_zeros() as usize) >> 3;
                let cand = p + 8 + lane;
                if (input[cand] | first_mask) == first
                    && (input[cand + last_off] | last_mask) == last
                    && (len == 2
                        || eq_ascii_i_u8(
                            &input[cand + 1..cand + last_off],
                            &lower_needle[1..last_off],
                        ))
                {
                    return Some(cand);
                }
                m &= m - 1;
            }
        }
        p += 16;
    }
    if end - p >= 8 {
        let mut m = swar_zero_bytes((load_u64_le(input, p) | msk0) ^ pat0)
            & swar_zero_bytes((load_u64_le(input, p + last_off) | msk1) ^ pat1);
        while m != 0 {
            let lane = (m.trailing_zeros() as usize) >> 3;
            let cand = p + lane;
            if (input[cand] | first_mask) == first
                && (input[cand + last_off] | last_mask) == last
                && (len == 2
                    || eq_ascii_i_u8(
                        &input[cand + 1..cand + last_off],
                        &lower_needle[1..last_off],
                    ))
            {
                return Some(cand);
            }
            m &= m - 1;
        }
        p += 8;
    }
    while p < end {
        if (input[p] | first_mask) == first
            && (input[p + last_off] | last_mask) == last
            && (len == 2 || eq_ascii_i_u8(&input[p + 1..p + last_off], &lower_needle[1..last_off]))
        {
            return Some(p);
        }
        p += 1;
    }
    None
}

#[inline]
pub(crate) fn find_required_latin1_unpolled(
    input: &[u8],
    required: &RequiredLiteral,
    start: usize,
    last_start: usize,
) -> Option<usize> {
    let bytes = required.bytes.as_deref()?;
    if required.ignore_case_ascii {
        find_literal_latin1_ascii_i_unpolled(input, bytes, start, last_start)
    } else {
        find_literal_latin1_unpolled(input, bytes, start, last_start)
    }
}

#[inline]
pub(crate) fn skip_first_latin1_unpolled(
    input: &[u8],
    first: &FirstSet,
    fast: FirstFast,
    start: usize,
    limit: usize,
) -> Option<usize> {
    let slice = &input[start..limit];
    let rel = match fast {
        FirstFast::SingleByte(b) => memchr1_u8(slice, b),
        FirstFast::TwoBytes(b1, b2) => memchr2_u8(slice, b1, b2),
        FirstFast::ThreeBytes(b1, b2, b3) => memchr3_u8(slice, b1, b2, b3),
        FirstFast::Range(lo, hi) => memchr_range_u8(slice, lo, hi),
        FirstFast::Bitmap => slice.iter().position(|&b| first.contains_byte(b)),
        FirstFast::Any => Some(0),
        FirstFast::None => None,
    };
    rel.map(|off| start + off)
}

/// Find exact Latin-1 literal in `input[start..=last_start]` (charging `poller`).
#[inline]
pub(crate) fn find_literal_latin1(
    input: &[u8],
    needle: &[u8],
    start: usize,
    last_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    if needle.len() > input.len().saturating_sub(start) {
        return Ok(None);
    }
    let len = needle.len();
    if len == 0 {
        return Ok(Some(start));
    }
    let last_start = last_start.min(input.len() - len);
    if start > last_start {
        return Ok(None);
    }
    // Fast leaf path when the whole scan fits inside the current poll budget.
    if last_start - start + len < poller.remaining as usize {
        if let Some(found) = find_literal_latin1_unpolled(input, needle, start, last_start) {
            poller.remaining -= (found - start + len) as u32;
            return Ok(Some(found));
        }
        poller.remaining -= (last_start - start + 1) as u32;
        return Ok(None);
    }
    find_literal_latin1_polled(input, needle, start, last_start, poller)
}

#[cold]
#[inline(never)]
fn find_literal_latin1_polled(
    input: &[u8],
    needle: &[u8],
    start: usize,
    last_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    let len = needle.len();
    let first = needle[0];
    if len == 1 {
        let mut pos = start;
        while pos <= last_start {
            let end = (last_start + 1).min(pos.saturating_add(poller.remaining as usize));
            if let Some(off) = memchr1_u8(&input[pos..end], first) {
                poller.advance((off + 1) as u32)?;
                return Ok(Some(pos + off));
            }
            poller.advance((end - pos) as u32)?;
            pos = end;
        }
        return Ok(None);
    }

    // Two-byte 16-byte branchless SWAR prefilter.
    let mut pos = start;
    while pos <= last_start {
        let end = (last_start + 1).min(pos.saturating_add(poller.remaining as usize));
        if let Some(found) = find_literal_latin1_unpolled(input, needle, pos, end - 1) {
            poller.advance((found - pos + 1) as u32)?;
            poller.charge(len - 1)?;
            return Ok(Some(found));
        }
        poller.advance((end - pos) as u32)?;
        pos = end;
    }
    Ok(None)
}

/// Find case-insensitive ASCII literal (pre-lowercased) in Latin-1 `input`.
#[inline(never)]
pub(crate) fn find_literal_latin1_ascii_i(
    input: &[u8],
    lower_needle: &[u8],
    start: usize,
    last_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    if lower_needle.len() > input.len().saturating_sub(start) {
        return Ok(None);
    }
    let len = lower_needle.len();
    if len == 0 {
        return Ok(Some(start));
    }
    let last_start = last_start.min(input.len() - len);
    if start > last_start {
        return Ok(None);
    }
    let first = lower_needle[0];
    let first_mask: u8 = if first.is_ascii_lowercase() { 0x20 } else { 0 };
    if len == 1 {
        let first_alt = first ^ first_mask;
        let mut pos = start;
        while pos <= last_start {
            let end = (last_start + 1).min(pos.saturating_add(poller.remaining as usize));
            let found = if first_mask != 0 {
                memchr2_u8(&input[pos..end], first, first_alt)
            } else {
                memchr1_u8(&input[pos..end], first)
            };
            if let Some(off) = found {
                poller.advance((off + 1) as u32)?;
                return Ok(Some(pos + off));
            }
            poller.advance((end - pos) as u32)?;
            pos = end;
        }
        return Ok(None);
    }

    // Two-byte 16-lane vectorizable case-insensitive prefilter.
    let last_off = len - 1;
    let last = lower_needle[last_off];
    let last_mask: u8 = if last.is_ascii_lowercase() { 0x20 } else { 0 };
    let mut pos = start;
    while pos <= last_start {
        let end = (last_start + 1).min(pos.saturating_add(poller.remaining as usize));
        let span = end - pos;
        let full = span & !15;
        let (chunks0, _) = input[pos..pos + full].as_chunks::<16>();
        let (chunks1, _) = input[pos + last_off..pos + last_off + full].as_chunks::<16>();
        let mut p = pos;
        for (c0, c1) in chunks0.iter().zip(chunks1.iter()) {
            let mut hit = false;
            for j in 0..16 {
                hit |= ((c0[j] | first_mask) == first) & ((c1[j] | last_mask) == last);
            }
            if hit {
                for j in 0..16 {
                    if (c0[j] | first_mask) == first && (c1[j] | last_mask) == last {
                        let cand = p + j;
                        if len == 2
                            || eq_ascii_i_u8(
                                &input[cand + 1..cand + last_off],
                                &lower_needle[1..last_off],
                            )
                        {
                            poller.advance((cand - pos + 1) as u32)?;
                            poller.charge(len - 1)?;
                            return Ok(Some(cand));
                        }
                    }
                }
            }
            p += 16;
        }
        while p < end {
            if (input[p] | first_mask) == first
                && (input[p + last_off] | last_mask) == last
                && (len == 2
                    || eq_ascii_i_u8(&input[p + 1..p + last_off], &lower_needle[1..last_off]))
            {
                poller.advance((p - pos + 1) as u32)?;
                poller.charge(len - 1)?;
                return Ok(Some(p));
            }
            p += 1;
        }
        poller.advance((end - pos) as u32)?;
        pos = end;
    }
    Ok(None)
}

/// Find exact UTF-16 literal in `input[start..=last_start]`.
#[inline(never)]
pub(crate) fn find_literal_utf16(
    input: &[u16],
    needle: &[u16],
    start: usize,
    last_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    if needle.len() > input.len().saturating_sub(start) {
        return Ok(None);
    }
    let len = needle.len();
    if len == 0 {
        return Ok(Some(start));
    }
    let last_start = last_start.min(input.len() - len);
    if start > last_start {
        return Ok(None);
    }
    let first = needle[0];
    if len == 1 {
        let mut pos = start;
        while pos <= last_start {
            let end = (last_start + 1).min(pos.saturating_add(poller.remaining as usize));
            if let Some(off) = memchr1_u16(&input[pos..end], first) {
                poller.advance((off + 1) as u32)?;
                return Ok(Some(pos + off));
            }
            poller.advance((end - pos) as u32)?;
            pos = end;
        }
        return Ok(None);
    }

    // Two-unit 8-u16 branchless 64-bit SWAR prefilter.
    let last_off = len - 1;
    let last = needle[last_off];
    let pat0 = u64::from(first) * SWAR16_LO;
    let pat1 = u64::from(last) * SWAR16_LO;
    let mut pos = start;
    while pos <= last_start {
        let end = (last_start + 1).min(pos.saturating_add(poller.remaining as usize));
        let span = end - pos;
        let full = span & !7;
        let (chunks0, _) = input[pos..pos + full].as_chunks::<8>();
        let (chunks1, _) = input[pos + last_off..pos + last_off + full].as_chunks::<8>();
        let mut p = pos;
        for (c0, c1) in chunks0.iter().zip(chunks1.iter()) {
            let ma =
                swar_zero_u16s(pack4_u16(c0, 0) ^ pat0) & swar_zero_u16s(pack4_u16(c1, 0) ^ pat1);
            let mb =
                swar_zero_u16s(pack4_u16(c0, 4) ^ pat0) & swar_zero_u16s(pack4_u16(c1, 4) ^ pat1);
            if (ma | mb) != 0 {
                let mut m = ma;
                while m != 0 {
                    let lane = (m.trailing_zeros() as usize) >> 4;
                    let cand = p + lane;
                    if input[cand] == first
                        && input[cand + last_off] == last
                        && (len == 2 || input[cand + 1..cand + last_off] == needle[1..last_off])
                    {
                        poller.advance((cand - pos + 1) as u32)?;
                        poller.charge(len - 1)?;
                        return Ok(Some(cand));
                    }
                    m &= m - 1;
                }
                let mut m = mb;
                while m != 0 {
                    let lane = (m.trailing_zeros() as usize) >> 4;
                    let cand = p + 4 + lane;
                    if input[cand] == first
                        && input[cand + last_off] == last
                        && (len == 2 || input[cand + 1..cand + last_off] == needle[1..last_off])
                    {
                        poller.advance((cand - pos + 1) as u32)?;
                        poller.charge(len - 1)?;
                        return Ok(Some(cand));
                    }
                    m &= m - 1;
                }
            }
            p += 8;
        }
        while p < end {
            if input[p] == first
                && input[p + last_off] == last
                && (len == 2 || input[p + 1..p + last_off] == needle[1..last_off])
            {
                poller.advance((p - pos + 1) as u32)?;
                poller.charge(len - 1)?;
                return Ok(Some(p));
            }
            p += 1;
        }
        poller.advance((end - pos) as u32)?;
        pos = end;
    }
    Ok(None)
}

#[inline(never)]
fn find_literal_utf16_ascii_i(
    input: &[u16],
    lower_needle: &[u16],
    has_ks_unicode: bool,
    start: usize,
    last_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    if lower_needle.len() > input.len().saturating_sub(start) {
        return Ok(None);
    }
    let len = lower_needle.len();
    if len == 0 {
        return Ok(Some(start));
    }
    let last_start = last_start.min(input.len() - len);
    if start > last_start {
        return Ok(None);
    }
    let first = lower_needle[0];
    let first_b = first as u8;
    let first_upper = if first_b.is_ascii_lowercase() {
        u16::from(first_b ^ 0x20)
    } else {
        first
    };
    let first_extra: u16 = if has_ks_unicode && first_b == b'k' {
        0x212a
    } else if has_ks_unicode && first_b == b's' {
        0x017f
    } else {
        first
    };

    let mut pos = start;
    while pos <= last_start {
        let end = (last_start + 1).min(pos.saturating_add(poller.remaining as usize));
        for p in pos..end {
            let u = input[p];
            if (u == first || u == first_upper || u == first_extra)
                && (len == 1
                    || eq_ascii_i_u16(&input[p + 1..p + len], &lower_needle[1..], has_ks_unicode))
            {
                poller.advance((p - pos + 1) as u32)?;
                poller.charge(len - 1)?;
                return Ok(Some(p));
            }
        }
        poller.advance((end - pos) as u32)?;
        pos = end;
    }
    Ok(None)
}

pub(crate) fn find_required_latin1(
    input: &[u8],
    required: &RequiredLiteral,
    start: usize,
    last_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    let Some(bytes) = required.bytes.as_deref() else {
        return Ok(None);
    };
    if required.ignore_case_ascii {
        find_literal_latin1_ascii_i(input, bytes, start, last_start, poller)
    } else {
        find_literal_latin1(input, bytes, start, last_start, poller)
    }
}

fn find_required_utf16(
    input: &[u16],
    required: &RequiredLiteral,
    start: usize,
    last_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    if required.ignore_case_ascii {
        find_literal_utf16_ascii_i(
            input,
            &required.units,
            required.has_ks_unicode,
            start,
            last_start,
            poller,
        )
    } else {
        find_literal_utf16(input, &required.units, start, last_start, poller)
    }
}

/// Skip non-matching bytes in `input[pos..limit]` using `FirstSet` + 16-lane scans.
#[inline]
pub(crate) fn skip_first_latin1(
    input: &[u8],
    first: &FirstSet,
    first_fast: FirstFast,
    mut pos: usize,
    limit: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    match first_fast {
        FirstFast::Any => Ok((pos < limit).then_some(pos)),
        FirstFast::None => Ok(None),
        FirstFast::SingleByte(b) => {
            while pos < limit {
                let end = limit.min(pos.saturating_add(poller.remaining as usize));
                if let Some(off) = memchr1_u8(&input[pos..end], b) {
                    if off > 0 {
                        poller.advance(off as u32)?;
                    }
                    return Ok(Some(pos + off));
                }
                poller.advance((end - pos) as u32)?;
                pos = end;
            }
            Ok(None)
        }
        FirstFast::TwoBytes(b1, b2) => {
            while pos < limit {
                let end = limit.min(pos.saturating_add(poller.remaining as usize));
                if let Some(off) = memchr2_u8(&input[pos..end], b1, b2) {
                    if off > 0 {
                        poller.advance(off as u32)?;
                    }
                    return Ok(Some(pos + off));
                }
                poller.advance((end - pos) as u32)?;
                pos = end;
            }
            Ok(None)
        }
        FirstFast::ThreeBytes(b1, b2, b3) => {
            while pos < limit {
                let end = limit.min(pos.saturating_add(poller.remaining as usize));
                if let Some(off) = memchr3_u8(&input[pos..end], b1, b2, b3) {
                    if off > 0 {
                        poller.advance(off as u32)?;
                    }
                    return Ok(Some(pos + off));
                }
                poller.advance((end - pos) as u32)?;
                pos = end;
            }
            Ok(None)
        }
        FirstFast::Range(lo, hi) => {
            while pos < limit {
                let end = limit.min(pos.saturating_add(poller.remaining as usize));
                if let Some(off) = memchr_range_u8(&input[pos..end], lo, hi) {
                    if off > 0 {
                        poller.advance(off as u32)?;
                    }
                    return Ok(Some(pos + off));
                }
                poller.advance((end - pos) as u32)?;
                pos = end;
            }
            Ok(None)
        }
        FirstFast::Bitmap => {
            let bits = &first.latin1;
            while pos < limit {
                let end = limit.min(pos.saturating_add(poller.remaining as usize));
                let slice = &input[pos..end];
                let mut off = 0;
                while off < slice.len() {
                    if bitmap_contains(bits, slice[off]) {
                        if off > 0 {
                            poller.advance(off as u32)?;
                        }
                        return Ok(Some(pos + off));
                    }
                    off += 1;
                }
                poller.advance((end - pos) as u32)?;
                pos = end;
            }
            Ok(None)
        }
    }
}

#[inline(always)]
fn fast_repeat_matches_utf16(
    repeat: &FastClassRepeat,
    input: &[u16],
    position: usize,
    unicode: bool,
) -> Option<usize> {
    let (mut character, next) = read_character(input, position, unicode)?;
    let matched = if character < 256 {
        bitmap_contains(&repeat.latin1, character as u8)
    } else if let Some(uniform) = repeat.non_latin1_uniform {
        uniform
    } else {
        if repeat.ignore_case {
            character = canonicalize(character, unicode);
        }
        range_contains(&repeat.ranges, character) != repeat.inverted
    };
    matched.then_some(next)
}

#[inline(always)]
fn fast_repeat_matches_prev_utf16(
    repeat: &FastClassRepeat,
    input: &[u16],
    position: usize,
    lower_bound: usize,
    unicode: bool,
) -> Option<usize> {
    if position <= lower_bound {
        return None;
    }
    let (mut character, prev) = read_previous_character(input, position, unicode)?;
    if prev < lower_bound {
        return None;
    }
    let matched = if character < 256 {
        bitmap_contains(&repeat.latin1, character as u8)
    } else if let Some(uniform) = repeat.non_latin1_uniform {
        uniform
    } else {
        if repeat.ignore_case {
            character = canonicalize(character, unicode);
        }
        range_contains(&repeat.ranges, character) != repeat.inverted
    };
    matched.then_some(prev)
}

// ---- FastPlan handlers (zero AttemptState, zero Scratch) ----

#[inline(always)]
fn latin1_word_bounds_ok(
    input: &[u8],
    pos: usize,
    end: usize,
    word_start: bool,
    word_end: bool,
) -> bool {
    if word_start {
        let prev_w = pos > 0 && is_latin1_word(input[pos - 1]);
        let first_w = is_latin1_word(input[pos]);
        if prev_w == first_w {
            return false;
        }
    }
    if word_end {
        let last_w = is_latin1_word(input[end - 1]);
        let next_w = end < input.len() && is_latin1_word(input[end]);
        if last_w == next_w {
            return false;
        }
    }
    true
}

#[inline(always)]
fn utf16_word_bounds_ok(
    input: &[u16],
    pos: usize,
    end: usize,
    word_start: bool,
    word_end: bool,
    unicode: bool,
    unicode_i: bool,
) -> bool {
    if word_start {
        let prev_w =
            previous_character(input, pos, unicode).is_some_and(|ch| is_word(ch, unicode_i));
        let first_w =
            read_character(input, pos, unicode).is_some_and(|(ch, _)| is_word(ch, unicode_i));
        if prev_w == first_w {
            return false;
        }
    }
    if word_end {
        let last_w =
            previous_character(input, end, unicode).is_some_and(|ch| is_word(ch, unicode_i));
        let next_w =
            read_character(input, end, unicode).is_some_and(|(ch, _)| is_word(ch, unicode_i));
        if last_w == next_w {
            return false;
        }
    }
    true
}

fn exec_exact_literal_latin1(
    lit: &ExactLiteral,
    input: &[u8],
    candidate: usize,
    fixed_start: bool,
    poller: &mut FastPoller<'_>,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    let Some(bytes) = lit.bytes.as_deref() else {
        return Ok(None);
    };
    let len = bytes.len();
    if len > input.len() - candidate {
        return Ok(None);
    }
    if fixed_start {
        let matched = (if lit.ignore_case_ascii {
            eq_ascii_i_u8(&input[candidate..candidate + len], bytes)
        } else {
            &input[candidate..candidate + len] == bytes
        }) && latin1_word_bounds_ok(
            input,
            candidate,
            candidate + len,
            lit.word_start,
            lit.word_end,
        );
        return Ok(matched.then_some(candidate..candidate + len));
    }
    let last_start = input.len() - len;
    let mut pos = candidate;
    while pos <= last_start {
        let found = if lit.ignore_case_ascii {
            find_literal_latin1_ascii_i(input, bytes, pos, last_start, poller)?
        } else {
            find_literal_latin1(input, bytes, pos, last_start, poller)?
        };
        let Some(hit) = found else {
            return Ok(None);
        };
        if latin1_word_bounds_ok(input, hit, hit + len, lit.word_start, lit.word_end) {
            return Ok(Some(hit..hit + len));
        }
        pos = hit + 1;
    }
    Ok(None)
}

#[inline(never)]
fn exec_exact_literal_utf16(
    lit: &ExactLiteral,
    input: &[u16],
    candidate: usize,
    fixed_start: bool,
    unicode: bool,
    ignore_case: bool,
    poller: &mut FastPoller<'_>,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    let len = lit.units.len();
    if len > input.len() - candidate {
        return Ok(None);
    }
    let unicode_i = unicode && ignore_case;
    if fixed_start {
        let matched = (if lit.ignore_case_ascii {
            eq_ascii_i_u16(
                &input[candidate..candidate + len],
                &lit.units,
                lit.has_ks_unicode,
            )
        } else {
            input[candidate..candidate + len] == *lit.units
        }) && utf16_word_bounds_ok(
            input,
            candidate,
            candidate + len,
            lit.word_start,
            lit.word_end,
            unicode,
            unicode_i,
        );
        return Ok(matched.then_some(candidate..candidate + len));
    }
    let last_start = input.len() - len;
    let mut pos = candidate;
    while pos <= last_start {
        let found = if lit.ignore_case_ascii {
            find_literal_utf16_ascii_i(
                input,
                &lit.units,
                lit.has_ks_unicode,
                pos,
                last_start,
                poller,
            )?
        } else {
            find_literal_utf16(input, &lit.units, pos, last_start, poller)?
        };
        let Some(hit) = found else {
            return Ok(None);
        };
        if utf16_word_bounds_ok(
            input,
            hit,
            hit + len,
            lit.word_start,
            lit.word_end,
            unicode,
            unicode_i,
        ) {
            return Ok(Some(hit..hit + len));
        }
        pos = hit + 1;
    }
    Ok(None)
}

fn exec_single_class_repeat_latin1(
    rep: &FastClassRepeat,
    first: &FirstSet,
    first_fast: FirstFast,
    input: &[u8],
    mut candidate: usize,
    sticky: bool,
    poller: &mut FastPoller<'_>,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    let min = rep.minimum as usize;
    let max = rep.maximum.map_or(usize::MAX, |m| m as usize);
    let len = input.len();
    loop {
        if min > len - candidate {
            return Ok(None);
        }
        if !sticky {
            let Some(pos) =
                skip_first_latin1(input, first, first_fast, candidate, len - min + 1, poller)?
            else {
                return Ok(None);
            };
            candidate = pos;
        } else if !bitmap_contains(&rep.latin1, input[candidate]) {
            return Ok(None);
        }
        let max_end = len.min(candidate.saturating_add(max));
        poller.step()?;
        let mut p = candidate + 1;
        while p < max_end {
            let chunk_end = max_end.min(p.saturating_add(poller.remaining as usize));
            let mut stopped = false;
            let mut q = p;
            if let Some(sb) = rep.single_byte {
                while q < chunk_end {
                    if input[q] != sb {
                        stopped = true;
                        break;
                    }
                    q += 1;
                }
            } else {
                while q < chunk_end {
                    if !bitmap_contains(&rep.latin1, input[q]) {
                        stopped = true;
                        break;
                    }
                    q += 1;
                }
            }
            let scanned = q - p;
            if scanned > 0 {
                poller.advance(scanned as u32)?;
            }
            p = q;
            if stopped {
                break;
            }
        }
        if p - candidate >= min {
            return Ok(Some(candidate..p));
        }
        if sticky {
            return Ok(None);
        }
        // The entire run `candidate..p` was shorter than `min`, and `input[p]`
        // did not match, so no start inside `candidate..=p` can succeed!
        candidate = p + 1;
        if candidate > len {
            return Ok(None);
        }
    }
}

#[inline(never)]
fn exec_single_class_repeat_utf16(
    rep: &FastClassRepeat,
    first: &FirstSet,
    input: &[u16],
    mut candidate: usize,
    unicode: bool,
    sticky: bool,
    poller: &mut FastPoller<'_>,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    let min = rep.minimum as usize;
    let max = rep.maximum.map_or(usize::MAX, |m| m as usize);
    let len = input.len();
    loop {
        while candidate < len && !first.contains(input[candidate]) {
            if sticky {
                return Ok(None);
            }
            poller.step()?;
            candidate = advance_string_index(input, candidate, unicode);
        }
        if min > len - candidate {
            return Ok(None);
        }
        let mut count = 0usize;
        let mut p = candidate;
        while count < max {
            poller.step()?;
            let Some(next) = fast_repeat_matches_utf16(rep, input, p, unicode) else {
                break;
            };
            p = next;
            count += 1;
        }
        if count >= min {
            return Ok(Some(candidate..p));
        }
        if sticky {
            return Ok(None);
        }
        // `p` either reached EOF or failed the class; advance past `p`.
        if p >= len {
            return Ok(None);
        }
        candidate = advance_string_index(input, p, unicode);
    }
}

fn scan_repeat_forward_latin1(
    rep: &FastClassRepeat,
    input: &[u8],
    start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    let min = rep.minimum as usize;
    let max = rep.maximum.map_or(usize::MAX, |m| m as usize);
    let len = input.len();
    if min > len - start {
        return Ok(None);
    }
    let max_end = len.min(start.saturating_add(max));
    let mut p = start;
    while p < max_end {
        let chunk_end = max_end.min(p.saturating_add(poller.remaining as usize));
        let mut q = p;
        let mut stopped = false;
        while q < chunk_end {
            if !bitmap_contains(&rep.latin1, input[q]) {
                stopped = true;
                break;
            }
            q += 1;
        }
        let scanned = q - p;
        if scanned > 0 {
            poller.advance(scanned as u32)?;
        }
        p = q;
        if stopped {
            break;
        }
    }
    if p - start >= min {
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

fn scan_repeat_backward_latin1(
    rep: &FastClassRepeat,
    input: &[u8],
    min_start: usize,
    poller: &mut FastPoller<'_>,
) -> Result<Option<usize>, ExecutionStop> {
    let min = rep.minimum as usize;
    let max = rep.maximum.map_or(usize::MAX, |m| m as usize);
    let len = input.len();
    if min > len - min_start {
        return Ok(None);
    }
    let floor = min_start.max(len.saturating_sub(max));
    let mut p = len;
    while p > floor {
        let chunk_floor = floor.max(p.saturating_sub(poller.remaining as usize));
        let mut q = p;
        let mut stopped = false;
        while q > chunk_floor {
            if !bitmap_contains(&rep.latin1, input[q - 1]) {
                stopped = true;
                break;
            }
            q -= 1;
        }
        let scanned = p - q;
        if scanned > 0 {
            poller.advance(scanned as u32)?;
        }
        p = q;
        if stopped {
            break;
        }
    }
    if len - p >= min {
        Ok(Some(p))
    } else {
        Ok(None)
    }
}

pub(crate) fn exec_single_class_repeat_latin1_unpolled(
    rep: &FastClassRepeat,
    first: &FirstSet,
    first_fast: FirstFast,
    input: &[u8],
    mut candidate: usize,
    sticky: bool,
) -> Option<Range<usize>> {
    let min = rep.minimum as usize;
    let max = rep.maximum.map_or(usize::MAX, |m| m as usize);
    let len = input.len();
    loop {
        if min > len - candidate {
            return None;
        }
        if !sticky {
            candidate =
                skip_first_latin1_unpolled(input, first, first_fast, candidate, len - min + 1)?;
        } else if !bitmap_contains(&rep.latin1, input[candidate]) {
            return None;
        }
        let max_end = len.min(candidate.saturating_add(max));
        let mut p = candidate + 1;
        if let Some(sb) = rep.single_byte {
            while p < max_end && input[p] == sb {
                p += 1;
            }
        } else {
            while p < max_end && bitmap_contains(&rep.latin1, input[p]) {
                p += 1;
            }
        }
        if p - candidate >= min {
            return Some(candidate..p);
        }
        if sticky {
            return None;
        }
        candidate = p + 1;
        if candidate > len {
            return None;
        }
    }
}

#[inline]
pub(crate) fn exec_start_or_end_class_latin1_unpolled(
    start_prefix: Option<&FastClassRepeat>,
    end_suffix: &FastClassRepeat,
    input: &[u8],
    candidate: usize,
    sticky: bool,
) -> Option<Range<usize>> {
    let len = input.len();
    if candidate == 0
        && let Some(prefix) = start_prefix
    {
        let min = prefix.minimum as usize;
        if min <= len {
            let max_end = len.min(prefix.maximum.map_or(usize::MAX, |m| m as usize));
            let mut p = 0;
            while p < max_end && bitmap_contains(&prefix.latin1, input[p]) {
                p += 1;
            }
            if p >= min {
                return Some(0..p);
            }
        }
    }
    let min = end_suffix.minimum as usize;
    if min > len - candidate {
        return None;
    }
    let floor =
        candidate.max(len.saturating_sub(end_suffix.maximum.map_or(usize::MAX, |m| m as usize)));
    let mut p = len;
    while p > floor && bitmap_contains(&end_suffix.latin1, input[p - 1]) {
        p -= 1;
    }
    if len - p < min || (sticky && p != candidate) {
        return None;
    }
    Some(p..len)
}

#[inline]
pub(crate) fn exec_exact_literal_latin1_unpolled(
    lit: &ExactLiteral,
    input: &[u8],
    candidate: usize,
    fixed_start: bool,
) -> Option<Range<usize>> {
    let bytes = lit.bytes.as_deref()?;
    let len = bytes.len();
    if len > input.len() - candidate {
        return None;
    }
    if fixed_start {
        let matched = (if lit.ignore_case_ascii {
            eq_ascii_i_u8(&input[candidate..candidate + len], bytes)
        } else {
            &input[candidate..candidate + len] == bytes
        }) && latin1_word_bounds_ok(
            input,
            candidate,
            candidate + len,
            lit.word_start,
            lit.word_end,
        );
        return matched.then_some(candidate..candidate + len);
    }
    let last_start = input.len() - len;
    if !lit.word_start && !lit.word_end {
        let found = if lit.ignore_case_ascii {
            find_literal_latin1_ascii_i_unpolled(input, bytes, candidate, last_start)
        } else {
            find_literal_latin1_unpolled(input, bytes, candidate, last_start)
        };
        return found.map(|pos| pos..pos + len);
    }
    let mut pos = candidate;
    while pos <= last_start {
        let found = if lit.ignore_case_ascii {
            find_literal_latin1_ascii_i_unpolled(input, bytes, pos, last_start)
        } else {
            find_literal_latin1_unpolled(input, bytes, pos, last_start)
        }?;
        if latin1_word_bounds_ok(input, found, found + len, lit.word_start, lit.word_end) {
            return Some(found..found + len);
        }
        pos = found + 1;
    }
    None
}

fn exec_start_or_end_class_latin1(
    start_prefix: Option<&FastClassRepeat>,
    end_suffix: &FastClassRepeat,
    input: &[u8],
    candidate: usize,
    sticky: bool,
    poller: &mut FastPoller<'_>,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    if candidate == 0
        && let Some(prefix) = start_prefix
        && let Some(end) = scan_repeat_forward_latin1(prefix, input, 0, poller)?
    {
        return Ok(Some(0..end));
    }
    let Some(end_start) = scan_repeat_backward_latin1(end_suffix, input, candidate, poller)? else {
        return Ok(None);
    };
    if sticky && end_start != candidate {
        return Ok(None);
    }
    Ok(Some(end_start..input.len()))
}

#[inline(never)]
fn exec_start_or_end_class_utf16(
    start_prefix: Option<&FastClassRepeat>,
    end_suffix: &FastClassRepeat,
    input: &[u16],
    candidate: usize,
    unicode: bool,
    sticky: bool,
    poller: &mut FastPoller<'_>,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    if candidate == 0
        && let Some(prefix) = start_prefix
    {
        let min = prefix.minimum as usize;
        let max = prefix.maximum.map_or(usize::MAX, |m| m as usize);
        let mut p = 0usize;
        let mut count = 0usize;
        while count < max {
            poller.step()?;
            let Some(next) = fast_repeat_matches_utf16(prefix, input, p, unicode) else {
                break;
            };
            p = next;
            count += 1;
        }
        if count >= min {
            return Ok(Some(0..p));
        }
    }
    let min = end_suffix.minimum as usize;
    let max = end_suffix.maximum.map_or(usize::MAX, |m| m as usize);
    let mut p = input.len();
    let mut count = 0usize;
    while count < max && p > candidate {
        poller.step()?;
        let Some(prev) = fast_repeat_matches_prev_utf16(end_suffix, input, p, candidate, unicode)
        else {
            break;
        };
        p = prev;
        count += 1;
    }
    if count < min {
        return Ok(None);
    }
    if sticky && p != candidate {
        return Ok(None);
    }
    Ok(Some(p..input.len()))
}

// ---- FastProgram VM (specialized Latin-1 & UTF-16) ----

#[inline(always)]
fn matches_follow_stop_latin1(input: &[u8], pos: usize, set: &FirstSet, allow_eof: bool) -> bool {
    if pos < input.len() {
        set.contains_byte(input[pos])
    } else {
        allow_eof
    }
}

/// Fast-forward a lazy Latin-1 `OP_CLASS_REPEAT` from `pos` up to `remaining`
/// additional characters until `pos` hits a byte matching `follow_stop` (or EOF
/// when `allow_eof`), or until the repeated class stops matching.
#[inline]
fn advance_lazy_to_stop_latin1(
    rep: &FastClassRepeat,
    input: &[u8],
    mut pos: usize,
    mut remaining: usize,
    poller: &mut FastPoller<'_>,
) -> Result<(usize, usize), ExecutionStop> {
    let FollowStop::MustMatch {
        set,
        fast,
        allow_eof,
    } = rep.follow_stop
    else {
        return Ok((pos, remaining));
    };
    let input_len = input.len();
    let max_end = input_len.min(pos.saturating_add(remaining));
    // Ultra-fast path: `[\s\S]*?` / dotAll `.*?` matches EVERY byte, so jump
    // directly with 16-lane `skip_first_latin1` to the next `follow_stop` byte!
    if rep.latin1 == [u64::MAX; 4] {
        let next = match skip_first_latin1(input, &set, fast, pos, max_end, poller)? {
            Some(hit) => hit,
            None => max_end,
        };
        let advanced = next - pos;
        if remaining != usize::MAX {
            remaining -= advanced;
        }
        return Ok((next, remaining));
    }
    while pos < max_end {
        let chunk_end = max_end.min(pos.saturating_add(poller.remaining as usize));
        let mut q = pos;
        let mut stopped = false;
        while q < chunk_end {
            let b = input[q];
            if set.contains_byte(b) || !bitmap_contains(&rep.latin1, b) {
                stopped = true;
                break;
            }
            q += 1;
        }
        let advanced = q - pos;
        if advanced > 0 {
            poller.advance(advanced as u32)?;
            if remaining != usize::MAX {
                remaining -= advanced;
            }
            pos = q;
        }
        if stopped {
            break;
        }
    }
    let _ = allow_eof;
    Ok((pos, remaining))
}

#[inline]
fn restore_backtrack_fast_latin1(
    state: &mut AttemptState,
    fast: &FastProgram,
    input: &[u8],
    poller: &mut FastPoller<'_>,
) -> Result<bool, ExecutionStop> {
    loop {
        let Some(frame) = state.controls.pop() else {
            state.current_checkpoint = 0;
            return Ok(false);
        };
        state.rollback_to(frame.undo_len);
        state.position = frame.position;
        match frame.kind {
            ControlKind::Split { pc } => {
                state.sync_current_checkpoint();
                state.pc = pc;
                return Ok(true);
            }
            ControlKind::Repeat {
                pc,
                limit,
                greedy: true,
            } => {
                let rep = &fast.repeats[fast.ops[pc - 1].b as usize];
                let mut try_pos = state.position;
                if let FollowStop::MustMatch { set, allow_eof, .. } = rep.follow_stop {
                    while try_pos > limit
                        && !matches_follow_stop_latin1(input, try_pos, &set, allow_eof)
                    {
                        try_pos -= 1;
                    }
                    if !matches_follow_stop_latin1(input, try_pos, &set, allow_eof) {
                        continue;
                    }
                }
                state.position = try_pos;
                state.pc = pc;
                if try_pos > limit {
                    let previous = try_pos - 1;
                    let checkpoint = state.allocate_checkpoint()?;
                    state.controls.push(ControlFrame {
                        position: previous,
                        checkpoint,
                        ..frame
                    });
                    state.current_checkpoint = checkpoint;
                } else {
                    state.sync_current_checkpoint();
                }
                return Ok(true);
            }
            ControlKind::Repeat {
                pc,
                limit,
                greedy: false,
            } => {
                poller.step()?;
                let rep = &fast.repeats[fast.ops[pc - 1].b as usize];
                let pos = state.position;
                if pos >= input.len() || !bitmap_contains(&rep.latin1, input[pos]) {
                    continue;
                }
                let rem_after_one = if limit == usize::MAX {
                    limit
                } else {
                    limit - 1
                };
                let (next, rem_left) =
                    advance_lazy_to_stop_latin1(rep, input, pos + 1, rem_after_one, poller)?;
                state.position = next;
                state.pc = pc;
                if rem_left > 0 && next < input.len() && bitmap_contains(&rep.latin1, input[next]) {
                    let checkpoint = state.allocate_checkpoint()?;
                    state.controls.push(ControlFrame {
                        kind: ControlKind::Repeat {
                            pc,
                            limit: rem_left,
                            greedy: false,
                        },
                        position: next,
                        checkpoint,
                        ..frame
                    });
                    state.current_checkpoint = checkpoint;
                } else {
                    state.sync_current_checkpoint();
                }
                return Ok(true);
            }
            ControlKind::LookAhead {
                negative: false, ..
            } => {}
            ControlKind::LookAhead {
                negative: true,
                target,
            } => {
                state.sync_current_checkpoint();
                state.pc = target;
                return Ok(true);
            }
        }
    }
}

#[inline(never)]
fn restore_backtrack_fast_utf16(
    state: &mut AttemptState,
    fast: &FastProgram,
    input: &[u16],
    unicode: bool,
    poller: &mut FastPoller<'_>,
) -> Result<bool, ExecutionStop> {
    loop {
        let Some(frame) = state.controls.pop() else {
            state.current_checkpoint = 0;
            return Ok(false);
        };
        state.rollback_to(frame.undo_len);
        state.position = frame.position;
        match frame.kind {
            ControlKind::Split { pc } => {
                state.sync_current_checkpoint();
                state.pc = pc;
                return Ok(true);
            }
            ControlKind::Repeat {
                pc,
                limit,
                greedy: true,
            } => {
                state.pc = pc;
                if state.position > limit {
                    let (_, previous) = read_previous_character(input, state.position, unicode)
                        .expect("repeat endpoint follows a character");
                    let checkpoint = state.allocate_checkpoint()?;
                    state.controls.push(ControlFrame {
                        position: previous,
                        checkpoint,
                        ..frame
                    });
                    state.current_checkpoint = checkpoint;
                } else {
                    state.sync_current_checkpoint();
                }
                return Ok(true);
            }
            ControlKind::Repeat {
                pc,
                limit,
                greedy: false,
            } => {
                poller.step()?;
                let rep = &fast.repeats[fast.ops[pc - 1].b as usize];
                let Some(next) = fast_repeat_matches_utf16(rep, input, state.position, unicode)
                else {
                    continue;
                };
                state.position = next;
                state.pc = pc;
                if limit > 1 {
                    let checkpoint = state.allocate_checkpoint()?;
                    state.controls.push(ControlFrame {
                        kind: ControlKind::Repeat {
                            pc,
                            limit: if limit == usize::MAX {
                                limit
                            } else {
                                limit - 1
                            },
                            greedy: false,
                        },
                        position: next,
                        checkpoint,
                        ..frame
                    });
                    state.current_checkpoint = checkpoint;
                } else {
                    state.sync_current_checkpoint();
                }
                return Ok(true);
            }
            ControlKind::LookAhead {
                negative: false, ..
            } => {}
            ControlKind::LookAhead {
                negative: true,
                target,
            } => {
                state.sync_current_checkpoint();
                state.pc = target;
                return Ok(true);
            }
        }
    }
}

#[inline(always)]
fn is_latin1_line_terminator(byte: u8) -> bool {
    byte == b'\n' || byte == b'\r'
}

#[inline(always)]
fn is_latin1_space(byte: u8) -> bool {
    matches!(byte, 0x09..=0x0d | 0x20 | 0xa0)
}

#[inline(always)]
fn is_latin1_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn run_fast_latin1<const SPAN_ONLY: bool>(
    fast: &FastProgram,
    input: &[u8],
    unicode: bool,
    start_candidate: usize,
    poller: &mut FastPoller<'_>,
    state: &mut AttemptState,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    let ops = &*fast.ops;
    let input_len = input.len();

    macro_rules! fail_branch {
        () => {{
            if !state.controls.is_empty()
                && restore_backtrack_fast_latin1(state, fast, input, poller)?
            {
                continue;
            }
            return Ok(None);
        }};
    }

    loop {
        poller.step()?;
        let pc = state.pc;
        let op = ops[pc];
        state.pc = pc + 1;

        match op.op {
            OP_CHAR => {
                let pos = state.position;
                if pos >= input_len {
                    fail_branch!();
                }
                let mut ch = u32::from(input[pos]);
                if op.a != 0 {
                    ch = if ch < 128 {
                        if unicode {
                            u32::from((ch as u8).to_ascii_lowercase())
                        } else {
                            u32::from((ch as u8).to_ascii_uppercase())
                        }
                    } else {
                        canonicalize(ch, unicode)
                    };
                }
                if ch != op.c {
                    fail_branch!();
                }
                state.position = pos + 1;
            }
            OP_LITERAL_LATIN1 => {
                let pos = state.position;
                let len = usize::from(op.b);
                if len > input_len - pos {
                    fail_branch!();
                }
                let off = op.c as usize;
                if input[pos..pos + len] != fast.lit_bytes[off..off + len] {
                    fail_branch!();
                }
                state.position = pos + len;
            }
            OP_LITERAL_ASCII_I => {
                let pos = state.position;
                let len = usize::from(op.b);
                if len > input_len - pos {
                    fail_branch!();
                }
                let off = op.c as usize;
                if !eq_ascii_i_u8(&input[pos..pos + len], &fast.lit_bytes[off..off + len]) {
                    fail_branch!();
                }
                state.position = pos + len;
            }
            OP_LITERAL_UTF16 => {
                // Contains at least one code unit > 0xFF, impossible in Latin-1.
                fail_branch!();
            }
            OP_DOT => {
                let pos = state.position;
                if pos >= input_len || is_latin1_line_terminator(input[pos]) {
                    fail_branch!();
                }
                state.position = pos + 1;
            }
            OP_ANY => {
                let pos = state.position;
                if pos >= input_len {
                    fail_branch!();
                }
                state.position = pos + 1;
            }
            OP_SPACE => {
                let pos = state.position;
                if pos >= input_len || is_latin1_space(input[pos]) == (op.a != 0) {
                    fail_branch!();
                }
                state.position = pos + 1;
            }
            OP_BITMAP => {
                let pos = state.position;
                if pos >= input_len || !bitmap_contains(&fast.bitmaps[op.b as usize], input[pos]) {
                    fail_branch!();
                }
                state.position = pos + 1;
            }
            OP_RANGE => {
                let pos = state.position;
                if pos >= input_len
                    || !bitmap_contains(&fast.ranges[op.b as usize].latin1, input[pos])
                {
                    fail_branch!();
                }
                state.position = pos + 1;
            }
            OP_CLASS_REPEAT => {
                let rep = &fast.repeats[op.b as usize];
                let min = rep.minimum as usize;
                let mut pos = state.position;
                if min > input_len - pos {
                    fail_branch!();
                }
                if min > 0 {
                    let req_end = pos + min;
                    if min < poller.remaining as usize {
                        let start_p = pos;
                        if let Some(sb) = rep.single_byte {
                            while pos < req_end && input[pos] == sb {
                                pos += 1;
                            }
                        } else {
                            while pos < req_end && bitmap_contains(&rep.latin1, input[pos]) {
                                pos += 1;
                            }
                        }
                        if pos < req_end {
                            poller.remaining -= (pos - start_p + 1) as u32;
                            fail_branch!();
                        }
                        poller.remaining -= min as u32;
                    } else {
                        let mut failed = false;
                        while pos < req_end {
                            let chunk_end =
                                req_end.min(pos.saturating_add(poller.remaining as usize));
                            let mut q = pos;
                            if let Some(sb) = rep.single_byte {
                                while q < chunk_end {
                                    if input[q] != sb {
                                        failed = true;
                                        break;
                                    }
                                    q += 1;
                                }
                            } else {
                                while q < chunk_end {
                                    if !bitmap_contains(&rep.latin1, input[q]) {
                                        failed = true;
                                        break;
                                    }
                                    q += 1;
                                }
                            }
                            let scanned = (q - pos) + usize::from(failed);
                            if scanned > 0 {
                                poller.advance(scanned as u32)?;
                            }
                            pos = q;
                            if failed {
                                break;
                            }
                        }
                        if failed {
                            fail_branch!();
                        }
                    }
                }
                let min_pos = pos;
                let remaining = rep.maximum.map_or(usize::MAX, |m| m as usize - min);
                if rep.greedy {
                    let max_end = input_len.min(pos.saturating_add(remaining));
                    if max_end - pos < poller.remaining as usize {
                        let start_p = pos;
                        if let Some(sb) = rep.single_byte {
                            while pos < max_end && input[pos] == sb {
                                pos += 1;
                            }
                        } else {
                            while pos < max_end && bitmap_contains(&rep.latin1, input[pos]) {
                                pos += 1;
                            }
                        }
                        let scanned = (pos - start_p) + usize::from(pos < max_end);
                        poller.remaining = poller.remaining.saturating_sub(scanned as u32).max(1);
                    } else {
                        while pos < max_end {
                            let chunk_end =
                                max_end.min(pos.saturating_add(poller.remaining as usize));
                            let mut q = pos;
                            let mut stopped = false;
                            if let Some(sb) = rep.single_byte {
                                while q < chunk_end {
                                    if input[q] != sb {
                                        stopped = true;
                                        break;
                                    }
                                    q += 1;
                                }
                            } else {
                                while q < chunk_end {
                                    if !bitmap_contains(&rep.latin1, input[q]) {
                                        stopped = true;
                                        break;
                                    }
                                    q += 1;
                                }
                            }
                            let scanned = (q - pos) + usize::from(stopped);
                            if scanned > 0 {
                                poller.advance(scanned as u32)?;
                            }
                            pos = q;
                            if stopped {
                                break;
                            }
                        }
                    }
                    if !rep.possessive {
                        if let FollowStop::MustMatch { set, allow_eof, .. } = rep.follow_stop {
                            while pos > min_pos
                                && !matches_follow_stop_latin1(input, pos, &set, allow_eof)
                            {
                                pos -= 1;
                            }
                            if !matches_follow_stop_latin1(input, pos, &set, allow_eof) {
                                fail_branch!();
                            }
                        }
                        state.position = pos;
                        if pos != min_pos {
                            state.push_repeat(state.pc, pos - 1, min_pos, true)?;
                        }
                    } else {
                        state.position = pos;
                    }
                } else if matches!(rep.follow_stop, FollowStop::AtMatch) {
                    state.position = pos;
                } else {
                    let (next, rem_left) =
                        advance_lazy_to_stop_latin1(rep, input, pos, remaining, poller)?;
                    state.position = next;
                    if rem_left != 0
                        && next < input_len
                        && bitmap_contains(&rep.latin1, input[next])
                    {
                        state.push_repeat(state.pc, next, rem_left, false)?;
                    }
                }
            }
            OP_BYTE_DISPATCH => {
                let pos = state.position;
                if pos >= input_len {
                    fail_branch!();
                }
                let byte = input[pos];
                let table = &fast.dispatches[op.b as usize];
                if byte < 128 {
                    let target = table.ascii[byte as usize];
                    if target == u16::MAX {
                        fail_branch!();
                    }
                    state.pc = usize::from(target);
                } else {
                    if table.non_ascii == u32::MAX {
                        fail_branch!();
                    }
                    state.pc = table.non_ascii as usize;
                }
            }
            OP_LINE_START => {
                let pos = state.position;
                if pos != 0 && (op.a == 0 || !is_latin1_line_terminator(input[pos - 1])) {
                    fail_branch!();
                }
            }
            OP_LINE_END => {
                let pos = state.position;
                if pos != input_len && (op.a == 0 || !is_latin1_line_terminator(input[pos])) {
                    fail_branch!();
                }
            }
            OP_WORD_BOUNDARY => {
                let pos = state.position;
                let prev = pos > 0 && is_latin1_word(input[pos - 1]);
                let curr = pos < input_len && is_latin1_word(input[pos]);
                if (prev != curr) == ((op.a & 1) != 0) {
                    fail_branch!();
                }
            }
            OP_PREV => {
                if state.position == 0 {
                    fail_branch!();
                }
                state.position -= 1;
            }
            OP_BACKREF => {
                debug_assert!(!SPAN_ONLY);
                let captures = &fast.backrefs[op.b as usize];
                let ignore_case = (op.a & 1) != 0;
                let backward = (op.a & 2) != 0;
                let participating = captures.iter().find_map(|&c| {
                    let idx = usize::from(c) * 2;
                    match (state.captures[idx], state.captures[idx + 1]) {
                        (Some(s), Some(e)) => Some((s, e)),
                        _ => None,
                    }
                });
                if let Some((s, e)) = participating {
                    let next = if backward {
                        match_backward_back_reference(
                            input,
                            s,
                            e,
                            state.position,
                            unicode,
                            ignore_case,
                        )
                    } else {
                        match_back_reference(input, s, e, state.position, unicode, ignore_case)
                    };
                    let Some(new_pos) = next else {
                        fail_branch!();
                    };
                    state.position = new_pos;
                }
            }
            OP_LOOKAHEAD => {
                state.push_lookahead(op.a != 0, op.c as usize)?;
            }
            OP_LOOKAHEAD_END => {
                if op.a == 0 {
                    state.finish_positive_lookahead(pc)?;
                } else {
                    state.reject_negative_lookahead(pc)?;
                    fail_branch!();
                }
            }
            OP_JUMP => {
                state.pc = op.c as usize;
            }
            OP_SPLIT_NEXT => {
                state.push_backtrack(op.c as usize)?;
            }
            OP_SPLIT_JUMP => {
                state.push_backtrack(state.pc)?;
                state.pc = op.c as usize;
            }
            OP_SPLIT => {
                state.push_backtrack(op.c as usize)?;
                state.pc = usize::from(op.b);
            }
            OP_MATCH => {
                return Ok(Some(start_candidate..state.position));
            }
            OP_SAVE_START => {
                if !SPAN_ONLY {
                    let pos = Some(state.position);
                    state.captures_dirty = true;
                    if state.controls.is_empty() {
                        state.captures[usize::from(op.a) * 2] = pos;
                        while ops[state.pc].op == OP_SAVE_START {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.captures[usize::from(next.a) * 2] = pos;
                        }
                    } else {
                        state.set_capture(usize::from(op.a) * 2, pos)?;
                        while ops[state.pc].op == OP_SAVE_START {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.set_capture(usize::from(next.a) * 2, pos)?;
                        }
                    }
                }
            }
            OP_SAVE_END => {
                if !SPAN_ONLY {
                    let pos = Some(state.position);
                    state.captures_dirty = true;
                    if state.controls.is_empty() {
                        state.captures[usize::from(op.a) * 2 + 1] = pos;
                        while ops[state.pc].op == OP_SAVE_END {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.captures[usize::from(next.a) * 2 + 1] = pos;
                        }
                    } else {
                        state.set_capture(usize::from(op.a) * 2 + 1, pos)?;
                        while ops[state.pc].op == OP_SAVE_END {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.set_capture(usize::from(next.a) * 2 + 1, pos)?;
                        }
                    }
                }
            }
            OP_RESET_CAPTURES => {
                if !SPAN_ONLY && state.captures_dirty {
                    let from = op.a;
                    let to = op.b as u8;
                    for capture in from..=to {
                        let start = usize::from(capture) * 2;
                        if state.captures[start].is_some() {
                            state.set_capture(start, None)?;
                        }
                        if state.captures[start + 1].is_some() {
                            state.set_capture(start + 1, None)?;
                        }
                    }
                }
            }
            OP_SET_REGISTER => {
                state.registers_dirty = true;
                state.set_register(usize::from(op.a), RegisterValue::Counter(op.c))?;
            }
            OP_LOOP => {
                let reg = usize::from(op.a);
                let RegisterValue::Counter(value) = state.registers[reg] else {
                    return Err(ProgramError::CounterRegisterExpected { pc, register: op.a }.into());
                };
                let value = value.wrapping_sub(1);
                state.registers_dirty = true;
                state.set_register(reg, RegisterValue::Counter(value))?;
                if value != 0 {
                    state.pc = op.c as usize;
                }
            }
            OP_SAVE_POSITION => {
                state.registers_dirty = true;
                state.set_register(usize::from(op.a), RegisterValue::Position(state.position))?;
            }
            OP_CHECK_ADVANCE => {
                let reg = usize::from(op.a);
                let RegisterValue::Position(position) = state.registers[reg] else {
                    return Err(
                        ProgramError::PositionRegisterExpected { pc, register: op.a }.into(),
                    );
                };
                if position == state.position {
                    fail_branch!();
                }
            }
            OP_CAPTURE_CLASS_REPEAT => {
                let rep = &fast.repeats[op.b as usize];
                let min = rep.minimum as usize;
                let start_pos = state.position;
                let mut pos = start_pos;
                if min > input_len - pos {
                    fail_branch!();
                }
                if min > 0 {
                    let req_end = pos + min;
                    let mut failed = false;
                    while pos < req_end {
                        let chunk_end = req_end.min(pos.saturating_add(poller.remaining as usize));
                        let mut q = pos;
                        if let Some(sb) = rep.single_byte {
                            while q < chunk_end {
                                if input[q] != sb {
                                    failed = true;
                                    break;
                                }
                                q += 1;
                            }
                        } else {
                            while q < chunk_end {
                                if !bitmap_contains(&rep.latin1, input[q]) {
                                    failed = true;
                                    break;
                                }
                                q += 1;
                            }
                        }
                        let scanned = (q - pos) + usize::from(failed);
                        if scanned > 0 {
                            poller.advance(scanned as u32)?;
                        }
                        pos = q;
                        if failed {
                            break;
                        }
                    }
                    if failed {
                        fail_branch!();
                    }
                }
                let remaining = rep.maximum.map_or(usize::MAX, |m| m as usize - min);
                let max_end = input_len.min(pos.saturating_add(remaining));
                if max_end - pos < poller.remaining as usize {
                    let start_p = pos;
                    if let Some(sb) = rep.single_byte {
                        while pos < max_end && input[pos] == sb {
                            pos += 1;
                        }
                    } else {
                        while pos < max_end && bitmap_contains(&rep.latin1, input[pos]) {
                            pos += 1;
                        }
                    }
                    let scanned = (pos - start_p) + usize::from(pos < max_end);
                    poller.remaining = poller.remaining.saturating_sub(scanned as u32).max(1);
                } else {
                    while pos < max_end {
                        let chunk_end = max_end.min(pos.saturating_add(poller.remaining as usize));
                        let mut q = pos;
                        let mut stopped = false;
                        if let Some(sb) = rep.single_byte {
                            while q < chunk_end {
                                if input[q] != sb {
                                    stopped = true;
                                    break;
                                }
                                q += 1;
                            }
                        } else {
                            while q < chunk_end {
                                if !bitmap_contains(&rep.latin1, input[q]) {
                                    stopped = true;
                                    break;
                                }
                                q += 1;
                            }
                        }
                        let scanned = (q - pos) + usize::from(stopped);
                        if scanned > 0 {
                            poller.advance(scanned as u32)?;
                        }
                        pos = q;
                        if stopped {
                            break;
                        }
                    }
                }
                state.position = pos;
                if !SPAN_ONLY {
                    let slot = usize::from(op.a) * 2;
                    state.captures_dirty = true;
                    if state.controls.is_empty() {
                        state.captures[slot] = Some(start_pos);
                        state.captures[slot + 1] = Some(pos);
                    } else {
                        state.set_capture(slot, Some(start_pos))?;
                        state.set_capture(slot + 1, Some(pos))?;
                    }
                }
            }
            OP_JUMP_IF_NOT_BYTE => {
                let pos = state.position;
                if pos >= input_len || input[pos] != op.a {
                    state.pc = op.c as usize;
                }
            }
            OP_JUMP_IF_NOT_BITMAP => {
                let pos = state.position;
                if pos >= input_len || !bitmap_contains(&fast.bitmaps[op.b as usize], input[pos]) {
                    state.pc = op.c as usize;
                }
            }
            _ => unreachable!("invalid fast opcode"),
        }
    }
}

#[inline(never)]
fn run_fast_utf16<const SPAN_ONLY: bool>(
    fast: &FastProgram,
    input: &[u16],
    unicode: bool,
    start_candidate: usize,
    poller: &mut FastPoller<'_>,
    state: &mut AttemptState,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    let ops = &*fast.ops;
    let input_len = input.len();

    macro_rules! fail_branch {
        () => {{
            if !state.controls.is_empty()
                && restore_backtrack_fast_utf16(state, fast, input, unicode, poller)?
            {
                continue;
            }
            return Ok(None);
        }};
    }

    loop {
        poller.step()?;
        let pc = state.pc;
        let op = ops[pc];
        state.pc = pc + 1;

        match op.op {
            OP_CHAR => {
                let Some((mut character, next)) = read_character(input, state.position, unicode)
                else {
                    fail_branch!();
                };
                if op.a != 0 {
                    character = canonicalize(character, unicode);
                }
                if character != op.c {
                    fail_branch!();
                }
                state.position = next;
            }
            OP_LITERAL_LATIN1 => {
                let pos = state.position;
                let len = usize::from(op.b);
                if len > input_len - pos {
                    fail_branch!();
                }
                let off = op.c as usize;
                let pat = &fast.lit_bytes[off..off + len];
                let slice = &input[pos..pos + len];
                let mut ok = true;
                for (&u, &b) in slice.iter().zip(pat.iter()) {
                    if u != u16::from(b) {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    fail_branch!();
                }
                state.position = pos + len;
            }
            OP_LITERAL_ASCII_I => {
                let pos = state.position;
                let len = usize::from(op.b);
                if len > input_len - pos {
                    fail_branch!();
                }
                let off = op.c as usize;
                let pat = &fast.lit_bytes[off..off + len];
                let slice = &input[pos..pos + len];
                let has_ks = op.a != 0;
                let mut ok = true;
                for (&u, &b) in slice.iter().zip(pat.iter()) {
                    let folded = if u < 128 {
                        (u as u8).to_ascii_lowercase()
                    } else if has_ks {
                        let c = canonicalize(u32::from(u), true);
                        if c < 128 { c as u8 } else { 0xff }
                    } else {
                        0xff
                    };
                    if folded != b {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    fail_branch!();
                }
                state.position = pos + len;
            }
            OP_LITERAL_UTF16 => {
                let pos = state.position;
                let len = usize::from(op.b);
                if len > input_len - pos {
                    fail_branch!();
                }
                let off = op.c as usize;
                if input[pos..pos + len] != fast.lit_units[off..off + len] {
                    fail_branch!();
                }
                state.position = pos + len;
            }
            OP_DOT => {
                let Some((character, next)) = read_character(input, state.position, unicode) else {
                    fail_branch!();
                };
                if is_line_terminator(character) {
                    fail_branch!();
                }
                state.position = next;
            }
            OP_ANY => {
                let Some((_, next)) = read_character(input, state.position, unicode) else {
                    fail_branch!();
                };
                state.position = next;
            }
            OP_SPACE => {
                let Some((character, next)) = read_character(input, state.position, unicode) else {
                    fail_branch!();
                };
                if is_space(character) == (op.a != 0) {
                    fail_branch!();
                }
                state.position = next;
            }
            OP_BITMAP => {
                let Some((character, next)) = read_character(input, state.position, unicode) else {
                    fail_branch!();
                };
                let matched = if character < 256 {
                    bitmap_contains(&fast.bitmaps[op.b as usize], character as u8)
                } else {
                    op.a != 0
                };
                if !matched {
                    fail_branch!();
                }
                state.position = next;
            }
            OP_RANGE => {
                let Some((mut character, next)) = read_character(input, state.position, unicode)
                else {
                    fail_branch!();
                };
                let range_data = &fast.ranges[op.b as usize];
                let matched = if character < 256 {
                    bitmap_contains(&range_data.latin1, character as u8)
                } else {
                    if range_data.ignore_case {
                        character = canonicalize(character, unicode);
                    }
                    range_contains(&range_data.ranges, character) != range_data.inverted
                };
                if !matched {
                    fail_branch!();
                }
                state.position = next;
            }
            OP_CLASS_REPEAT => {
                let rep = &fast.repeats[op.b as usize];
                let mut count = 0u32;
                let mut failed = false;
                while count < rep.minimum {
                    poller.step()?;
                    let Some(next) = fast_repeat_matches_utf16(rep, input, state.position, unicode)
                    else {
                        failed = true;
                        break;
                    };
                    state.position = next;
                    count += 1;
                }
                if failed {
                    fail_branch!();
                }
                let min_pos = state.position;
                let remaining = rep
                    .maximum
                    .map_or(usize::MAX, |maximum| (maximum - count) as usize);
                if rep.greedy {
                    let mut optional = 0usize;
                    let mut previous = state.position;
                    while optional < remaining {
                        poller.step()?;
                        let Some(next) =
                            fast_repeat_matches_utf16(rep, input, state.position, unicode)
                        else {
                            break;
                        };
                        previous = state.position;
                        state.position = next;
                        optional += 1;
                    }
                    if !rep.possessive && state.position != min_pos {
                        state.push_repeat(state.pc, previous, min_pos, true)?;
                    }
                } else if remaining != 0 {
                    state.push_repeat(state.pc, state.position, remaining, false)?;
                }
            }
            OP_BYTE_DISPATCH => {
                let pos = state.position;
                if pos >= input_len {
                    fail_branch!();
                }
                let unit = input[pos];
                let table = &fast.dispatches[op.b as usize];
                if unit < 128 {
                    let target = table.ascii[unit as usize];
                    if target == u16::MAX {
                        fail_branch!();
                    }
                    state.pc = usize::from(target);
                } else {
                    if table.non_ascii == u32::MAX {
                        fail_branch!();
                    }
                    state.pc = table.non_ascii as usize;
                }
            }
            OP_LINE_START => {
                if state.position != 0
                    && (op.a == 0
                        || previous_character(input, state.position, unicode)
                            .is_none_or(|c| !is_line_terminator(c)))
                {
                    fail_branch!();
                }
            }
            OP_LINE_END => {
                if state.position != input_len
                    && (op.a == 0
                        || read_character(input, state.position, unicode)
                            .is_none_or(|(c, _)| !is_line_terminator(c)))
                {
                    fail_branch!();
                }
            }
            OP_WORD_BOUNDARY => {
                let ignore_case = (op.a & 2) != 0;
                let previous = previous_character(input, state.position, unicode)
                    .is_some_and(|c| is_word(c, ignore_case && unicode));
                let current = read_character(input, state.position, unicode)
                    .is_some_and(|(c, _)| is_word(c, ignore_case && unicode));
                if (previous != current) == ((op.a & 1) != 0) {
                    fail_branch!();
                }
            }
            OP_PREV => {
                let Some((_, previous)) = read_previous_character(input, state.position, unicode)
                else {
                    fail_branch!();
                };
                state.position = previous;
            }
            OP_BACKREF => {
                debug_assert!(!SPAN_ONLY);
                let captures = &fast.backrefs[op.b as usize];
                let ignore_case = (op.a & 1) != 0;
                let backward = (op.a & 2) != 0;
                let participating = captures.iter().find_map(|&c| {
                    let idx = usize::from(c) * 2;
                    match (state.captures[idx], state.captures[idx + 1]) {
                        (Some(s), Some(e)) => Some((s, e)),
                        _ => None,
                    }
                });
                if let Some((s, e)) = participating {
                    let next = if backward {
                        match_backward_back_reference(
                            input,
                            s,
                            e,
                            state.position,
                            unicode,
                            ignore_case,
                        )
                    } else {
                        match_back_reference(input, s, e, state.position, unicode, ignore_case)
                    };
                    let Some(new_pos) = next else {
                        fail_branch!();
                    };
                    state.position = new_pos;
                }
            }
            OP_LOOKAHEAD => {
                state.push_lookahead(op.a != 0, op.c as usize)?;
            }
            OP_LOOKAHEAD_END => {
                if op.a == 0 {
                    state.finish_positive_lookahead(pc)?;
                } else {
                    state.reject_negative_lookahead(pc)?;
                    fail_branch!();
                }
            }
            OP_JUMP => {
                state.pc = op.c as usize;
            }
            OP_SPLIT_NEXT => {
                state.push_backtrack(op.c as usize)?;
            }
            OP_SPLIT_JUMP => {
                state.push_backtrack(state.pc)?;
                state.pc = op.c as usize;
            }
            OP_SPLIT => {
                state.push_backtrack(op.c as usize)?;
                state.pc = usize::from(op.b);
            }
            OP_MATCH => {
                return Ok(Some(start_candidate..state.position));
            }
            OP_SAVE_START => {
                if !SPAN_ONLY {
                    let pos = Some(state.position);
                    state.captures_dirty = true;
                    if state.controls.is_empty() {
                        state.captures[usize::from(op.a) * 2] = pos;
                        while ops[state.pc].op == OP_SAVE_START {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.captures[usize::from(next.a) * 2] = pos;
                        }
                    } else {
                        state.set_capture(usize::from(op.a) * 2, pos)?;
                        while ops[state.pc].op == OP_SAVE_START {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.set_capture(usize::from(next.a) * 2, pos)?;
                        }
                    }
                }
            }
            OP_SAVE_END => {
                if !SPAN_ONLY {
                    let pos = Some(state.position);
                    state.captures_dirty = true;
                    if state.controls.is_empty() {
                        state.captures[usize::from(op.a) * 2 + 1] = pos;
                        while ops[state.pc].op == OP_SAVE_END {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.captures[usize::from(next.a) * 2 + 1] = pos;
                        }
                    } else {
                        state.set_capture(usize::from(op.a) * 2 + 1, pos)?;
                        while ops[state.pc].op == OP_SAVE_END {
                            let next = ops[state.pc];
                            state.pc += 1;
                            state.set_capture(usize::from(next.a) * 2 + 1, pos)?;
                        }
                    }
                }
            }
            OP_RESET_CAPTURES => {
                if !SPAN_ONLY && state.captures_dirty {
                    let from = op.a;
                    let to = op.b as u8;
                    for capture in from..=to {
                        let start = usize::from(capture) * 2;
                        if state.captures[start].is_some() {
                            state.set_capture(start, None)?;
                        }
                        if state.captures[start + 1].is_some() {
                            state.set_capture(start + 1, None)?;
                        }
                    }
                }
            }
            OP_SET_REGISTER => {
                state.registers_dirty = true;
                state.set_register(usize::from(op.a), RegisterValue::Counter(op.c))?;
            }
            OP_LOOP => {
                let reg = usize::from(op.a);
                let RegisterValue::Counter(value) = state.registers[reg] else {
                    return Err(ProgramError::CounterRegisterExpected { pc, register: op.a }.into());
                };
                let value = value.wrapping_sub(1);
                state.registers_dirty = true;
                state.set_register(reg, RegisterValue::Counter(value))?;
                if value != 0 {
                    state.pc = op.c as usize;
                }
            }
            OP_SAVE_POSITION => {
                state.registers_dirty = true;
                state.set_register(usize::from(op.a), RegisterValue::Position(state.position))?;
            }
            OP_CHECK_ADVANCE => {
                let reg = usize::from(op.a);
                let RegisterValue::Position(position) = state.registers[reg] else {
                    return Err(
                        ProgramError::PositionRegisterExpected { pc, register: op.a }.into(),
                    );
                };
                if position == state.position {
                    fail_branch!();
                }
            }
            OP_CAPTURE_CLASS_REPEAT => {
                let rep = &fast.repeats[op.b as usize];
                let start_pos = state.position;
                let mut count = 0u32;
                let mut failed = false;
                while count < rep.minimum {
                    poller.step()?;
                    let Some(next) = fast_repeat_matches_utf16(rep, input, state.position, unicode)
                    else {
                        failed = true;
                        break;
                    };
                    state.position = next;
                    count += 1;
                }
                if failed {
                    fail_branch!();
                }
                let remaining = rep.maximum.map_or(u32::MAX, |m| m - rep.minimum);
                let mut extra = 0u32;
                while extra < remaining {
                    poller.step()?;
                    let Some(next) = fast_repeat_matches_utf16(rep, input, state.position, unicode)
                    else {
                        break;
                    };
                    state.position = next;
                    extra += 1;
                }
                if !SPAN_ONLY {
                    let end_pos = state.position;
                    let slot = usize::from(op.a) * 2;
                    state.captures_dirty = true;
                    state.set_capture(slot, Some(start_pos))?;
                    state.set_capture(slot + 1, Some(end_pos))?;
                }
            }
            OP_JUMP_IF_NOT_BYTE => {
                let pos = state.position;
                if pos >= input_len || input[pos] != u16::from(op.a) {
                    state.pc = op.c as usize;
                }
            }
            OP_JUMP_IF_NOT_BITMAP => {
                let pos = state.position;
                let ok = pos < input_len && {
                    let u = input[pos];
                    if u < 256 {
                        bitmap_contains(&fast.bitmaps[op.b as usize], u as u8)
                    } else {
                        op.a != 0
                    }
                };
                if !ok {
                    state.pc = op.c as usize;
                }
            }
            _ => unreachable!("invalid fast opcode"),
        }
    }
}

// ---- Top-level search drivers (Latin-1 & UTF-16) ----

pub(crate) fn execute_fast_latin1<const SPAN_ONLY: bool>(
    state_slot: &mut Option<AttemptState>,
    cache: &ScratchCache,
    program: &CompiledRegExp,
    fast: &FastProgram,
    input: &[u8],
    start: usize,
    mut interrupted: &mut dyn FnMut() -> bool,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    if start > input.len() {
        return Err(ExecError::StartOutOfBounds {
            start,
            input_len: input.len(),
        }
        .into());
    }

    let flags = program.flags();
    let unicode = flags.is_unicode();
    let sticky = flags.contains(RegExpFlags::STICKY);
    let mut candidate = start; // Latin-1 has no surrogate pairs!
    let search = program.search();
    if search.anchored && candidate != 0 {
        return Ok(None);
    }
    if search.minimum > input.len() - candidate {
        return Ok(None);
    }
    let fixed_start = sticky || search.anchored;
    if fixed_start && candidate < input.len() && !search.first.contains_byte(input[candidate]) {
        return Ok(None);
    }

    // Immediate rejection if a required literal contains any non-Latin-1 unit.
    if let Some(required) = &search.required
        && required.bytes.is_none()
    {
        return Ok(None);
    }

    let initial_start = candidate;
    let mut deferred = if fixed_start {
        search.required.as_ref()
    } else {
        None
    };
    let first_checkpoint = if deferred.is_some() {
        REQUIRED_PREFILTER_DELAY
    } else {
        INTERRUPT_POLL_INTERVAL
    };
    let mut checkpoint = || {
        if let Some(required) = deferred.take() {
            let mut interrupt_only = || poll_interrupt(&mut interrupted);
            let interrupt_dyn: &mut dyn FnMut() -> Result<u32, ExecutionStop> = &mut interrupt_only;
            let mut scanner = Poller::new(interrupt_dyn);
            scanner.remaining = INTERRUPT_POLL_INTERVAL - REQUIRED_PREFILTER_DELAY;
            let search_start = initial_start.saturating_add(required.min_prefix);
            let last_start = required
                .max_prefix
                .map_or(input.len(), |prefix| initial_start.saturating_add(prefix));
            if find_required_latin1(input, required, search_start, last_start, &mut scanner)?
                .is_none()
            {
                return Err(ExecutionStop::Rejected);
            }
            return Ok(scanner.remaining);
        }
        poll_interrupt(&mut interrupted)
    };
    let checkpoint_dyn: &mut dyn FnMut() -> Result<u32, ExecutionStop> = &mut checkpoint;
    let mut poller = Poller::new(checkpoint_dyn);
    poller.remaining = first_checkpoint;

    if SPAN_ONLY || !search.fast_plan_span_only {
        match &search.fast_plan {
            FastPlan::Literal(lit) => {
                return exec_exact_literal_latin1(lit, input, candidate, fixed_start, &mut poller);
            }
            FastPlan::SingleClassRepeat(rep) => {
                return exec_single_class_repeat_latin1(
                    rep,
                    &search.first,
                    search.first_fast,
                    input,
                    candidate,
                    sticky,
                    &mut poller,
                );
            }
            FastPlan::StartOrEndClass {
                start_prefix,
                end_suffix,
            } => {
                return exec_start_or_end_class_latin1(
                    start_prefix.as_deref(),
                    end_suffix,
                    input,
                    candidate,
                    sticky,
                    &mut poller,
                );
            }
            FastPlan::None => {}
        }
    }

    if !SPAN_ONLY
        && input.len() < u32::MAX as usize
        && let Some(onepass) = program.onepass()
    {
        if state_slot.is_none() {
            *state_slot = Some(cache.take().unwrap_or_default());
        }
        let st = state_slot.as_mut().expect("state initialized");
        st.ensure_captures(program.capture_count())?;
        return onepass.exec_polled(
            input,
            candidate,
            fixed_start,
            search,
            &mut poller,
            &mut st.captures,
        );
    }

    if let Some(dfa) = program.dfa() {
        if SPAN_ONLY {
            return dfa.find_from(input, candidate, fixed_start, search, &mut poller);
        }
        if !dfa.matches_empty_at_start() {
            let Some(span) = dfa.find_from(input, candidate, fixed_start, search, &mut poller)?
            else {
                return Ok(None);
            };
            // DFA already located the exact leftmost-first match start; run the
            // capturing VM anchored once at `span.start`.
            if state_slot.is_none() {
                *state_slot = Some(cache.take().unwrap_or_default());
            }
            let st = state_slot.as_mut().expect("state initialized");
            st.prepare(
                program.capture_count(),
                program.register_count(),
                span.start,
            )?;
            st.reset_fast(span.start);
            return run_fast_latin1::<false>(fast, input, unicode, span.start, &mut poller, st);
        }
    }

    if let Some(max_len) = search.end_anchored_max_len {
        let min_cand = input.len().saturating_sub(max_len);
        if candidate < min_cand {
            if fixed_start {
                return Ok(None);
            }
            candidate = min_cand;
        }
    }

    let mut next_req_pos: Option<usize> = None;
    if !fixed_start && let Some(required) = &search.required {
        let search_start = candidate.saturating_add(required.min_prefix);
        let Some(pos) = find_required_latin1(
            input,
            required,
            search_start,
            input.len().saturating_sub(required.units.len()),
            &mut poller,
        )?
        else {
            return Ok(None);
        };
        next_req_pos = Some(pos);
        if let Some(prefix) = required.max_prefix {
            let lower = pos.saturating_sub(prefix);
            if candidate < lower {
                candidate = lower;
            }
        }
    }

    let mut state_prepared = false;
    loop {
        if !fixed_start
            && let Some(required) = &search.required
            && let Some(req_pos) = next_req_pos
            && candidate.saturating_add(required.min_prefix) > req_pos
        {
            let search_start = candidate.saturating_add(required.min_prefix);
            let Some(pos) = find_required_latin1(
                input,
                required,
                search_start,
                input.len().saturating_sub(required.units.len()),
                &mut poller,
            )?
            else {
                return Ok(None);
            };
            next_req_pos = Some(pos);
            if let Some(prefix) = required.max_prefix {
                let lower = pos.saturating_sub(prefix);
                if candidate < lower {
                    candidate = lower;
                }
            }
        }

        if search.minimum > input.len() - candidate {
            return Ok(None);
        }

        if !fixed_start && candidate < input.len() && !search.first.contains_byte(input[candidate])
        {
            let scan_limit = (input.len() - search.minimum)
                .saturating_add(1)
                .min(input.len());
            let Some(next_cand) = skip_first_latin1(
                input,
                &search.first,
                search.first_fast,
                candidate,
                scan_limit,
                &mut poller,
            )?
            else {
                return Ok(None);
            };
            candidate = next_cand;
            // Re-check required literal bound if we jumped past req_pos.
            if let Some(required) = &search.required
                && let Some(req_pos) = next_req_pos
                && candidate.saturating_add(required.min_prefix) > req_pos
            {
                continue;
            }
        }

        if search.minimum > input.len() - candidate {
            return Ok(None);
        }

        if !state_prepared {
            if state_slot.is_none() {
                *state_slot = Some(cache.take().unwrap_or_default());
            }
            let st = state_slot.as_mut().expect("state initialized");
            let cap_count = if SPAN_ONLY {
                1
            } else {
                program.capture_count()
            };
            st.prepare(cap_count, program.register_count(), candidate)?;
            state_prepared = true;
        }
        let st = state_slot.as_mut().expect("state initialized");
        st.reset_fast(candidate);
        if let Some(span) =
            run_fast_latin1::<SPAN_ONLY>(fast, input, unicode, candidate, &mut poller, st)?
        {
            return Ok(Some(span));
        }
        if fixed_start || candidate == input.len() {
            return Ok(None);
        }
        candidate += 1;
    }
}

#[inline(never)]
pub(crate) fn execute_fast_utf16<const SPAN_ONLY: bool>(
    state_slot: &mut Option<AttemptState>,
    cache: &ScratchCache,
    program: &CompiledRegExp,
    fast: &FastProgram,
    input: &[u16],
    start: usize,
    mut interrupted: &mut dyn FnMut() -> bool,
) -> Result<Option<Range<usize>>, ExecutionStop> {
    if start > input.len() {
        return Err(ExecError::StartOutOfBounds {
            start,
            input_len: input.len(),
        }
        .into());
    }

    let flags = program.flags();
    let unicode = flags.is_unicode();
    let sticky = flags.contains(RegExpFlags::STICKY);
    let mut candidate = normalize_start(input, start, unicode);
    let search = program.search();
    if search.anchored && candidate != 0 {
        return Ok(None);
    }
    if search.minimum > input.len() - candidate {
        return Ok(None);
    }
    let fixed_start = sticky || search.anchored;
    if fixed_start && candidate < input.len() && !search.first.contains(input[candidate]) {
        return Ok(None);
    }

    let initial_start = candidate;
    let mut deferred = if fixed_start {
        search.required.as_ref()
    } else {
        None
    };
    let first_checkpoint = if deferred.is_some() {
        REQUIRED_PREFILTER_DELAY
    } else {
        INTERRUPT_POLL_INTERVAL
    };
    let mut checkpoint = || {
        if let Some(required) = deferred.take() {
            let mut interrupt_only = || poll_interrupt(&mut interrupted);
            let interrupt_dyn: &mut dyn FnMut() -> Result<u32, ExecutionStop> = &mut interrupt_only;
            let mut scanner = Poller::new(interrupt_dyn);
            scanner.remaining = INTERRUPT_POLL_INTERVAL - REQUIRED_PREFILTER_DELAY;
            let search_start = initial_start.saturating_add(required.min_prefix);
            let last_start = required
                .max_prefix
                .map_or(input.len(), |prefix| initial_start.saturating_add(prefix));
            if find_required_utf16(input, required, search_start, last_start, &mut scanner)?
                .is_none()
            {
                return Err(ExecutionStop::Rejected);
            }
            return Ok(scanner.remaining);
        }
        poll_interrupt(&mut interrupted)
    };
    let checkpoint_dyn: &mut dyn FnMut() -> Result<u32, ExecutionStop> = &mut checkpoint;
    let mut poller = Poller::new(checkpoint_dyn);
    poller.remaining = first_checkpoint;

    if SPAN_ONLY || !search.fast_plan_span_only {
        match &search.fast_plan {
            FastPlan::Literal(lit) => {
                return exec_exact_literal_utf16(
                    lit,
                    input,
                    candidate,
                    fixed_start,
                    unicode,
                    flags.contains(RegExpFlags::IGNORE_CASE),
                    &mut poller,
                );
            }
            FastPlan::SingleClassRepeat(rep) => {
                return exec_single_class_repeat_utf16(
                    rep,
                    &search.first,
                    input,
                    candidate,
                    unicode,
                    sticky,
                    &mut poller,
                );
            }
            FastPlan::StartOrEndClass {
                start_prefix,
                end_suffix,
            } => {
                return exec_start_or_end_class_utf16(
                    start_prefix.as_deref(),
                    end_suffix,
                    input,
                    candidate,
                    unicode,
                    sticky,
                    &mut poller,
                );
            }
            FastPlan::None => {}
        }
    }

    if let Some(max_len) = search.end_anchored_max_len {
        let min_cand = input.len().saturating_sub(max_len);
        if candidate < min_cand {
            if fixed_start {
                return Ok(None);
            }
            candidate = normalize_start(input, min_cand, unicode);
        }
    }

    let mut next_req_pos: Option<usize> = None;
    if !fixed_start && let Some(required) = &search.required {
        let search_start = candidate.saturating_add(required.min_prefix);
        let Some(pos) = find_required_utf16(
            input,
            required,
            search_start,
            input.len().saturating_sub(required.units.len()),
            &mut poller,
        )?
        else {
            return Ok(None);
        };
        next_req_pos = Some(pos);
        if let Some(prefix) = required.max_prefix {
            let lower = pos.saturating_sub(prefix);
            while candidate < lower {
                poller.step()?;
                candidate = advance_string_index(input, candidate, unicode);
            }
        }
    }

    let mut state_prepared = false;
    loop {
        if !fixed_start
            && let Some(required) = &search.required
            && let Some(req_pos) = next_req_pos
            && candidate.saturating_add(required.min_prefix) > req_pos
        {
            let search_start = candidate.saturating_add(required.min_prefix);
            let Some(pos) = find_required_utf16(
                input,
                required,
                search_start,
                input.len().saturating_sub(required.units.len()),
                &mut poller,
            )?
            else {
                return Ok(None);
            };
            next_req_pos = Some(pos);
            if let Some(prefix) = required.max_prefix {
                let lower = pos.saturating_sub(prefix);
                while candidate < lower {
                    poller.step()?;
                    candidate = advance_string_index(input, candidate, unicode);
                }
            }
        }

        while candidate < input.len() && !search.first.contains(input[candidate]) {
            if fixed_start {
                return Ok(None);
            }
            poller.step()?;
            candidate = advance_string_index(input, candidate, unicode);
        }
        if search.minimum > input.len() - candidate {
            return Ok(None);
        }
        if !fixed_start
            && let Some(required) = &search.required
            && let Some(req_pos) = next_req_pos
            && candidate.saturating_add(required.min_prefix) > req_pos
        {
            continue;
        }

        if !state_prepared {
            if state_slot.is_none() {
                *state_slot = Some(cache.take().unwrap_or_default());
            }
            let st = state_slot.as_mut().expect("state initialized");
            let cap_count = if SPAN_ONLY {
                1
            } else {
                program.capture_count()
            };
            st.prepare(cap_count, program.register_count(), candidate)?;
            state_prepared = true;
        }
        let st = state_slot.as_mut().expect("state initialized");
        st.reset_fast(candidate);
        if let Some(span) =
            run_fast_utf16::<SPAN_ONLY>(fast, input, unicode, candidate, &mut poller, st)?
        {
            return Ok(Some(span));
        }
        if fixed_start || candidate == input.len() {
            return Ok(None);
        }
        candidate = advance_string_index(input, candidate, unicode);
    }
}
