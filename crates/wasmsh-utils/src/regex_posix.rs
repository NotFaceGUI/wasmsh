//! Thin wrapper over the `posix-regex` crate, shared by `sed` and `grep`.
//!
//! `posix-regex` is an ASCII-only POSIX BRE/ERE implementation with zero
//! runtime dependencies and `no_std` support, which keeps the wasm footprint
//! small and the license story clean.  We wrap it here so the callers
//! (`text_ops.rs` for now, potentially `search_ops.rs` later) don't need
//! to deal with its byte-slice API or builder pattern directly.
//!
//! ## API contract
//!
//! - Patterns are `&str`.  Input text is `&str`.  Byte offsets returned by
//!   matchers are byte offsets into the input string.  Callers that need
//!   character-level positions must translate themselves.
//! - Default dialect is POSIX **BRE** (matches GNU `sed` and `grep`
//!   without `-E`).  Use `Regex::compile_ere` for POSIX **ERE**
//!   (matches `awk`, `egrep`, `sed -E`).
//! - Patterns that fail to compile are surfaced as `Err(String)` so the
//!   caller can emit a human-readable diagnostic and fall back to literal
//!   matching if desired.
//! - Substitution replacement strings follow the `sed`/`grep` convention:
//!   `&` expands to the whole match, `\1`..`\9` expand to the Nth capture
//!   group, `\\` is a literal backslash.

#![allow(clippy::module_name_repetitions)]
// Some of the helpers below (`find`, `replace_nth`) are exposed for
// call sites that will be wired up incrementally — notably sed's `s//N`
// numeric flag.  They are exercised by unit tests in this module.
#![allow(dead_code)]

use std::borrow::Cow;
use std::fmt;

use posix_regex::compile::PosixRegexBuilder;
use posix_regex::PosixRegex;

/// A compiled POSIX regex.  Wraps `posix_regex::PosixRegex` with a
/// slimmer, `str`-oriented API.
///
/// `empty` is `true` when the source pattern was the empty string.
/// POSIX defines an empty regex as matching the null string at every
/// position in the subject — in practice this means `grep ""` matches
/// every line.  `posix-regex` reports zero matches for an empty
/// pattern, so we short-circuit the empty-pattern case in the wrapper
/// and behave as "always matches, with a zero-width match at position
/// zero."
pub(crate) struct Regex {
    inner: PosixRegex<'static>,
    empty: bool,
    has_end_anchor: bool,
}

impl Regex {
    /// Compile a pattern as POSIX BRE (the default dialect for `sed` and
    /// `grep` without `-E`).
    ///
    /// # Errors
    ///
    /// Returns a human-readable error string if the pattern cannot be
    /// parsed.
    pub(crate) fn compile_bre(pattern: &str) -> Result<Self, String> {
        Self::compile(pattern, false)
    }

    /// Compile a pattern as POSIX ERE (the default for `awk` and for
    /// `grep -E` / `sed -E`).
    ///
    /// # Errors
    ///
    /// Returns a human-readable error string if the pattern cannot be
    /// parsed.
    pub(crate) fn compile_ere(pattern: &str) -> Result<Self, String> {
        Self::compile(pattern, true)
    }

    fn compile(pattern: &str, extended: bool) -> Result<Self, String> {
        let empty = pattern.is_empty();
        let has_end_anchor = pattern.contains('$');
        let inner = PosixRegexBuilder::new(pattern.as_bytes())
            .with_default_classes()
            .extended(extended)
            .compile()
            .map_err(|e| format!("{e:?}"))?;
        Ok(Self {
            inner,
            empty,
            has_end_anchor,
        })
    }

    /// Return `true` if the regex matches anywhere in `subject`.
    pub(crate) fn is_match(&self, subject: &str) -> bool {
        if self.empty {
            return true;
        }
        if let Some(caps) = self
            .inner
            .matches(subject.as_bytes(), Some(1))
            .into_iter()
            .next()
        {
            if let Some((start, _)) = caps[0] {
                if subject.is_char_boundary(start) {
                    return true;
                }
                return self.find(subject).is_some();
            }
        }
        false
    }

    /// Find the first (leftmost-longest) match in `subject`, returning the
    /// byte offset range of the full match (group 0).
    ///
    /// The underlying engine does not implement POSIX leftmost-longest
    /// semantics for patterns ending in an anchor (e.g. `X+$` against
    /// `abcXXX` reports a one-char match at the end instead of the longest
    /// match starting at the first `X`). We correct that here: start from the
    /// engine's candidate, and if it does not begin at offset 0 and the
    /// pattern contains `$`, scan earlier offsets with an anchored match to
    /// find the true leftmost start.
    pub(crate) fn find(&self, subject: &str) -> Option<(usize, usize)> {
        let (_, rel_start, rel_end) = self.leftmost_match(subject, 0)?;
        Some((rel_start, rel_end))
    }

    /// Leftmost-longest match at or after byte offset `cursor` (which must lie
    /// on a UTF-8 character boundary).
    ///
    /// Captures and the returned range are relative to `cursor` and aligned to
    /// UTF-8 character boundaries; `^` is only allowed to match at absolute
    /// offset 0.
    fn leftmost_match(
        &self,
        subject: &str,
        cursor: usize,
    ) -> Option<(Box<[Option<(usize, usize)>]>, usize, usize)> {
        if self.empty {
            return Some((vec![Some((0, 0))].into_boxed_slice(), 0, 0));
        }
        let slice = &subject[cursor..];
        let mut no_start: Option<PosixRegex<'static>> = None;
        let mut offset = 0usize;
        while offset <= slice.len() {
            let sub = &slice[offset..];
            let allow_start = cursor + offset == 0;
            let matcher = if allow_start {
                &self.inner
            } else {
                no_start.get_or_insert_with(|| self.inner.clone().no_start(true))
            };
            let input = sub.as_bytes();
            let found = matcher
                .matches(input, Some(1))
                .into_iter()
                .next()
                .and_then(|caps| {
                    let (rel_start, rel_end) = caps[0]?;
                    if rel_start == 0 || !self.has_end_anchor {
                        Some((caps, rel_start, rel_end))
                    } else if let Some(anchored) = self.anchored_search(sub, rel_start, allow_start)
                    {
                        Some(anchored)
                    } else {
                        Some((caps, rel_start, rel_end))
                    }
                });

            let (mut caps, raw_start, raw_end) = found?;
            if !sub.is_char_boundary(raw_start) {
                let next = ceil_char_boundary(sub, raw_start);
                if next == 0 || offset + next > slice.len() {
                    return None;
                }
                offset += next;
                continue;
            }
            let adj_end = if raw_end > raw_start {
                ceil_char_boundary(sub, raw_end)
            } else {
                raw_start
            };
            for slot in &mut caps {
                if let Some((gs, ge)) = *slot {
                    let s = floor_char_boundary(sub, gs);
                    let e = if ge > gs {
                        ceil_char_boundary(sub, ge)
                    } else {
                        s
                    };
                    *slot = Some((offset + s, offset + e.max(s)));
                }
            }
            caps[0] = Some((offset + raw_start, offset + adj_end));
            return Some((caps, offset + raw_start, offset + adj_end));
        }
        None
    }

    /// Search starts `0..=limit` (on UTF-8 char boundaries) for an anchored
    /// match, returning the first. Runs with `no_start` for non-zero offsets so
    /// a pattern `^` cannot match past offset 0. Returned offsets are relative
    /// to `sub`.
    fn anchored_search(
        &self,
        sub: &str,
        limit: usize,
        allow_start_anchor: bool,
    ) -> Option<(Box<[Option<(usize, usize)>]>, usize, usize)> {
        let input = sub.as_bytes();
        let no_start = self.inner.clone().no_start(true);
        let max_start = limit.min(input.len());
        for start in 0..=max_start {
            if !sub.is_char_boundary(start) {
                continue;
            }
            let matcher = if start == 0 && allow_start_anchor {
                &self.inner
            } else {
                &no_start
            };
            if let Some(mut caps) = matcher.matches_exact(&input[start..]) {
                if let Some((rel_start, rel_end)) = caps[0] {
                    for slot in &mut caps {
                        if let Some((gs, ge)) = *slot {
                            *slot = Some((start + gs, start + ge));
                        }
                    }
                    return Some((caps, start + rel_start, start + rel_end));
                }
            }
        }
        None
    }

    /// Return all non-overlapping match ranges (byte offsets) in `subject`.
    ///
    /// Each element is the `(start, end)` pair for group 0 of one match.
    /// Zero-width matches advance by one UTF-8 character to avoid infinite loops.
    pub(crate) fn find_iter_offsets(&self, subject: &str) -> Vec<(usize, usize)> {
        if self.empty {
            return vec![(0, 0)];
        }
        let mut out = Vec::new();
        let mut cursor = 0usize;
        while cursor <= subject.len() {
            let Some((_, rel_start, rel_end)) = self.leftmost_match(subject, cursor) else {
                break;
            };
            let abs_start = cursor + rel_start;
            let abs_end = cursor + rel_end;
            out.push((abs_start, abs_end));
            if abs_end > abs_start {
                cursor = abs_end;
            } else if abs_end < subject.len() {
                cursor = abs_end + subject[abs_end..].chars().next().map_or(1, char::len_utf8);
            } else {
                break;
            }
        }
        out
    }

    /// Replace the first match of this regex in `subject` with
    /// `replacement`.  Returns the original string if no match.
    ///
    /// `replacement` supports `sed`-style expansions:
    ///
    /// - `&` or `\0` — full match
    /// - `\1`..`\9` — captured subgroup N (empty if absent)
    /// - `\\` — literal backslash
    /// - `\&` — literal `&`
    pub(crate) fn replace(&self, subject: &str, replacement: &str) -> String {
        self.replace_impl(subject, replacement, ReplaceMode::First)
    }

    /// Replace all non-overlapping matches of this regex in `subject`
    /// with `replacement`.  Empty-match handling follows sed's `g`
    /// semantics: a zero-width match advances the cursor by one byte.
    pub(crate) fn replace_all(&self, subject: &str, replacement: &str) -> String {
        self.replace_impl(subject, replacement, ReplaceMode::All)
    }

    /// Replace only the `nth` (1-based) match of this regex in `subject`.
    /// If `nth` is larger than the number of matches, returns `subject`
    /// unchanged.  This implements sed's `s///N` flag.
    pub(crate) fn replace_nth(&self, subject: &str, replacement: &str, nth: usize) -> String {
        if nth == 0 {
            return subject.to_string();
        }
        self.replace_impl(subject, replacement, ReplaceMode::Nth(nth))
    }

    /// Internal replace loop.
    ///
    /// We iterate one match at a time (calling `matches(remaining, 1)`)
    /// instead of `matches(all, None)` because `posix-regex` may return
    /// fewer results than expected for simple patterns when asked for
    /// all matches at once.  The find-then-advance loop is safe for all
    /// pattern types and handles zero-width matches correctly.
    fn replace_impl(&self, subject: &str, replacement: &str, mode: ReplaceMode) -> String {
        if self.empty {
            return subject.to_string();
        }

        let mut out = String::with_capacity(subject.len());
        let mut cursor = 0usize;
        let mut applied = 0usize;
        let mut match_count = 0usize;

        while cursor <= subject.len() {
            let Some((caps, rel_start, rel_end)) = self.next_match(subject, cursor) else {
                break;
            };

            match_count += 1;
            let should_apply = match mode {
                ReplaceMode::First => applied == 0,
                ReplaceMode::All => true,
                ReplaceMode::Nth(n) => match_count == n,
            };

            if !should_apply {
                let abs_end = cursor + rel_end;
                if rel_end > rel_start {
                    out.push_str(&subject[cursor..abs_end]);
                    cursor = abs_end;
                } else if abs_end < subject.len() {
                    let step = subject[abs_end..].chars().next().map_or(1, char::len_utf8);
                    out.push_str(&subject[cursor..abs_end + step]);
                    cursor = abs_end + step;
                } else {
                    out.push_str(&subject[cursor..]);
                    cursor = subject.len();
                    break;
                }
                continue;
            }

            out.push_str(&subject[cursor..cursor + rel_start]);
            let remaining_str = &subject[cursor..];
            append_replacement(&mut out, replacement, remaining_str, &caps);
            applied += 1;
            if matches!(mode, ReplaceMode::First | ReplaceMode::Nth(_)) {
                cursor += rel_end;
                break;
            }
            let abs_end = cursor + rel_end;
            if rel_end > rel_start {
                cursor = abs_end;
            } else if abs_end < subject.len() {
                if let Some(ch) = subject[abs_end..].chars().next() {
                    out.push(ch);
                    cursor = abs_end + ch.len_utf8();
                } else {
                    break;
                }
            } else {
                cursor = subject.len();
                break;
            }
        }

        // Append the tail.
        if cursor <= subject.len() {
            out.push_str(&subject[cursor..]);
        }
        out
    }

    /// Find the next match starting at `cursor` and return captures plus
    /// the relative start/end of the overall match.
    fn next_match(
        &self,
        subject: &str,
        cursor: usize,
    ) -> Option<(Vec<Option<(usize, usize)>>, usize, usize)> {
        let (caps, rel_start, rel_end) = self.leftmost_match(subject, cursor)?;
        Some((caps.to_vec(), rel_start, rel_end))
    }
}

#[derive(Clone, Copy)]
enum ReplaceMode {
    First,
    All,
    Nth(usize),
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Push the captured group slice (if present) from `caps[idx]` onto `out`.
fn push_capture(out: &mut String, subject: &str, caps: &[Option<(usize, usize)>], idx: usize) {
    if let Some(Some((s, e))) = caps.get(idx).copied() {
        if let Some(slice) = subject.get(s..e) {
            out.push_str(slice);
        }
    }
}

fn append_replacement_backslash(
    out: &mut String,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    subject: &str,
    caps: &[Option<(usize, usize)>],
) {
    let Some(&next) = chars.peek() else {
        out.push('\\');
        return;
    };
    if let Some(digit) = next.to_digit(10) {
        chars.next();
        push_capture(out, subject, caps, digit as usize);
        return;
    }
    chars.next();
    match next {
        '\\' => out.push('\\'),
        '&' => out.push('&'),
        'n' => out.push('\n'),
        't' => out.push('\t'),
        'r' => out.push('\r'),
        other => out.push(other),
    }
}

fn append_replacement(
    out: &mut String,
    template: &str,
    subject: &str,
    caps: &[Option<(usize, usize)>],
) {
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => append_replacement_backslash(out, &mut chars, subject, caps),
            '&' => push_capture(out, subject, caps, 0),
            other => out.push(other),
        }
    }
}

/// Compilation options for [`GrepMatcher`].
#[derive(Clone, Copy, Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct GrepMatcherOptions {
    pub extended: bool,
    pub fixed: bool,
    pub ignore_case: bool,
    pub word_match: bool,
}

/// Precompiled grep pattern matcher shared by `util_grep` and streaming
/// pipeline `grep`. Compiles patterns once per command invocation instead of
/// once per line, dispatches pure-literal patterns/alternations directly to
/// substring search, and prefilters regex branches with guaranteed leading
/// literal substrings when available.
pub struct GrepMatcher {
    needs_lowercase: bool,
    word_match: bool,
    patterns: Vec<CompiledGrepPattern>,
}

impl fmt::Debug for GrepMatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrepMatcher")
            .field("needs_lowercase", &self.needs_lowercase)
            .field("word_match", &self.word_match)
            .field("pattern_count", &self.patterns.len())
            .finish()
    }
}

enum CompiledGrepPattern {
    Branches(Vec<GrepBranch>),
}

enum GrepBranch {
    AlwaysMatch,
    Literal {
        needle: String,
        anchor_start: bool,
        anchor_end: bool,
    },
    Regex {
        re: Regex,
        required_literal: Option<String>,
    },
}

impl GrepMatcher {
    /// Compile a slice of grep patterns once for repeated line matching.
    pub fn compile(patterns: &[&str], options: GrepMatcherOptions) -> Self {
        let needs_lowercase = options.ignore_case
            && patterns
                .iter()
                .any(|p| pattern_needs_lowercase(p, options.fixed));
        let compiled = patterns
            .iter()
            .map(|pat| {
                let normalized: Cow<'_, str> = if needs_lowercase {
                    Cow::Owned(pat.to_lowercase())
                } else {
                    Cow::Borrowed(*pat)
                };
                compile_grep_pattern(&normalized, options.extended, options.fixed)
            })
            .collect();
        Self {
            needs_lowercase,
            word_match: options.word_match,
            patterns: compiled,
        }
    }

    /// Convenience wrapper accepting owned `String` patterns.
    pub fn compile_strings(patterns: &[String], options: GrepMatcherOptions) -> Self {
        let refs: Vec<&str> = patterns.iter().map(String::as_str).collect();
        Self::compile(&refs, options)
    }

    /// Return `true` if any compiled pattern matches `line`.
    pub fn is_match(&self, line: &str) -> bool {
        let haystack: Cow<'_, str> = if self.needs_lowercase {
            Cow::Owned(line.to_lowercase())
        } else {
            Cow::Borrowed(line)
        };
        self.patterns
            .iter()
            .any(|pat| pat.is_match(&haystack, self.word_match))
    }

    /// Find the first match per pattern for `grep -o`, returning slices
    /// mapped back to `line`'s original casing when byte lengths align.
    pub fn find_matches(&self, line: &str) -> Vec<String> {
        let haystack: Cow<'_, str> = if self.needs_lowercase {
            Cow::Owned(line.to_lowercase())
        } else {
            Cow::Borrowed(line)
        };
        let mut out = Vec::new();
        for pat in &self.patterns {
            if let Some((start, end)) = pat.find_first(&haystack, self.word_match) {
                out.push(slice_original_match(line, &haystack, start, end));
            }
        }
        out
    }
}

fn pattern_needs_lowercase(pattern: &str, fixed: bool) -> bool {
    if !fixed && (pattern.contains('[') || pattern.contains('\\')) {
        return true;
    }
    pattern
        .chars()
        .any(|c| c.to_lowercase().ne(c.to_uppercase()))
}

fn compile_grep_pattern(pattern: &str, extended: bool, fixed: bool) -> CompiledGrepPattern {
    if fixed {
        if pattern.is_empty() {
            return CompiledGrepPattern::Branches(vec![GrepBranch::AlwaysMatch]);
        }
        return CompiledGrepPattern::Branches(vec![GrepBranch::Literal {
            needle: pattern.to_string(),
            anchor_start: false,
            anchor_end: false,
        }]);
    }

    if extended {
        if let Some(parts) = split_ere_top_level_alternations(pattern) {
            if parts.len() > 1 {
                let mut branches = Vec::with_capacity(parts.len());
                let mut all_ok = true;
                for part in parts {
                    let Some(branch) = compile_single_branch(part, true) else {
                        all_ok = false;
                        break;
                    };
                    branches.push(branch);
                }
                if all_ok {
                    return CompiledGrepPattern::Branches(branches);
                }
            }
        }
    }

    if let Some(branch) = compile_single_branch(pattern, extended) {
        return CompiledGrepPattern::Branches(vec![branch]);
    }

    // Regex compile failed — fall back to literal matching (splitting ERE `|`
    // as historical fallback behaviour).
    if extended && pattern.contains('|') {
        let branches = pattern
            .split('|')
            .map(|alt| compile_fallback_literal(alt.trim()))
            .collect();
        return CompiledGrepPattern::Branches(branches);
    }
    CompiledGrepPattern::Branches(vec![compile_fallback_literal(pattern)])
}

fn compile_fallback_literal(pattern: &str) -> GrepBranch {
    let (anchor_start, rest) = pattern
        .strip_prefix('^')
        .map_or((false, pattern), |r| (true, r));
    let (anchor_end, core) = rest.strip_suffix('$').map_or((false, rest), |r| (true, r));
    if core.is_empty() && !anchor_start && !anchor_end {
        GrepBranch::AlwaysMatch
    } else {
        GrepBranch::Literal {
            needle: core.to_string(),
            anchor_start,
            anchor_end,
        }
    }
}

fn compile_single_branch(branch: &str, extended: bool) -> Option<GrepBranch> {
    if branch.is_empty() {
        return Some(GrepBranch::AlwaysMatch);
    }
    let (anchor_start, rest) = branch
        .strip_prefix('^')
        .map_or((false, branch), |r| (true, r));
    let (anchor_end, core) = rest.strip_suffix('$').map_or((false, rest), |r| (true, r));
    if !has_regex_meta(core, extended) {
        return Some(GrepBranch::Literal {
            needle: core.to_string(),
            anchor_start,
            anchor_end,
        });
    }
    let compiled = if extended {
        Regex::compile_ere(branch)
    } else {
        Regex::compile_bre(branch)
    };
    let re = compiled.ok()?;
    let required_literal = extract_leading_required_literal(branch, extended);
    Some(GrepBranch::Regex {
        re,
        required_literal,
    })
}

fn has_regex_meta(s: &str, extended: bool) -> bool {
    if extended {
        s.bytes().any(|b| {
            matches!(
                b,
                b'.' | b'*' | b'+' | b'?' | b'[' | b'(' | b')' | b'{' | b'|' | b'^' | b'$' | b'\\'
            )
        })
    } else {
        s.bytes()
            .any(|b| matches!(b, b'.' | b'*' | b'[' | b'^' | b'$' | b'\\'))
    }
}

/// Split an ERE pattern at top-level `|` boundaries outside `(...)`, `[...]`,
/// and backslash escapes. Returns `None` on unbalanced brackets/parens or a
/// trailing escape so the caller can let the full compiler or fallback handle it.
fn split_ere_top_level_alternations(pattern: &str) -> Option<Vec<&str>> {
    let bytes = pattern.as_bytes();
    let mut parts = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    let mut paren_depth = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return None;
                }
                i += 2;
            }
            b'[' => {
                i = skip_posix_bracket(bytes, i)?;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.checked_sub(1)?;
                i += 1;
            }
            b'|' if paren_depth == 0 => {
                parts.push(&pattern[seg_start..i]);
                seg_start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if paren_depth != 0 {
        return None;
    }
    parts.push(&pattern[seg_start..]);
    Some(parts)
}

/// Advance past a POSIX bracket expression starting at `bytes[start] == b'['`.
/// Returns the index immediately after the closing `]`, or `None` if unclosed.
fn skip_posix_bracket(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if i < bytes.len() && bytes[i] == b'^' {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b']' {
        i += 1;
    }
    while i < bytes.len() {
        if bytes[i] == b'[' && i + 1 < bytes.len() && matches!(bytes[i + 1], b':' | b'.' | b'=') {
            let delim = bytes[i + 1];
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == delim && bytes[i + 1] == b']' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return None;
            }
            continue;
        }
        if bytes[i] == b']' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Extract an unambiguous literal prefix that MUST appear in any string
/// matching `branch` (which has no top-level alternation). Used as a fast
/// substring prefilter before invoking the POSIX NFA.
fn extract_leading_required_literal(branch: &str, extended: bool) -> Option<String> {
    if !extended && branch.contains(r"\|") {
        return None;
    }
    let rest = branch.strip_prefix('^').unwrap_or(branch);
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(&next) = chars.peek() else {
                break;
            };
            if !extended && matches!(next, '?' | '*' | '{') {
                out.pop();
                break;
            }
            let escaped_literal = if extended {
                matches!(
                    next,
                    '.' | '/'
                        | '-'
                        | '['
                        | ']'
                        | '('
                        | ')'
                        | '+'
                        | '?'
                        | '*'
                        | '^'
                        | '$'
                        | '|'
                        | '\\'
                        | '{'
                        | '}'
                )
            } else {
                matches!(next, '.' | '[' | ']' | '*' | '^' | '$' | '\\')
            };
            if escaped_literal {
                chars.next();
                out.push(next);
                continue;
            }
            break;
        }
        let is_meta = if extended {
            matches!(
                ch,
                '.' | '*' | '+' | '?' | '[' | '(' | ')' | '{' | '|' | '^' | '$'
            )
        } else {
            matches!(ch, '.' | '*' | '[' | '^' | '$')
        };
        if is_meta {
            if matches!(ch, '?' | '*' | '{') {
                out.pop();
            }
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

impl CompiledGrepPattern {
    fn is_match(&self, haystack: &str, word_match: bool) -> bool {
        let Self::Branches(branches) = self;
        branches.iter().any(|b| b.is_match(haystack, word_match))
    }

    fn find_first(&self, haystack: &str, word_match: bool) -> Option<(usize, usize)> {
        let Self::Branches(branches) = self;
        let mut best: Option<(usize, usize)> = None;
        for branch in branches {
            if let Some((start, end)) = branch.find_first(haystack, word_match) {
                best = match best {
                    None => Some((start, end)),
                    Some((bs, be)) if start < bs || (start == bs && end > be) => Some((start, end)),
                    Some(prev) => Some(prev),
                };
            }
        }
        best
    }
}

impl GrepBranch {
    fn is_match(&self, haystack: &str, word_match: bool) -> bool {
        match self {
            Self::AlwaysMatch => true,
            Self::Literal {
                needle,
                anchor_start,
                anchor_end,
            } => literal_branch_find(haystack, needle, *anchor_start, *anchor_end, word_match)
                .is_some(),
            Self::Regex {
                re,
                required_literal,
            } => {
                if let Some(req) = required_literal {
                    if !haystack.contains(req.as_str()) {
                        return false;
                    }
                }
                if word_match {
                    re.find_iter_offsets(haystack)
                        .into_iter()
                        .any(|(start, end)| word_boundaries_ok(haystack, start, end))
                } else {
                    re.is_match(haystack)
                }
            }
        }
    }

    fn find_first(&self, haystack: &str, word_match: bool) -> Option<(usize, usize)> {
        match self {
            Self::AlwaysMatch => Some((0, 0)),
            Self::Literal {
                needle,
                anchor_start,
                anchor_end,
            } => literal_branch_find(haystack, needle, *anchor_start, *anchor_end, word_match),
            Self::Regex {
                re,
                required_literal,
            } => {
                if let Some(req) = required_literal {
                    if !haystack.contains(req.as_str()) {
                        return None;
                    }
                }
                if word_match {
                    re.find_iter_offsets(haystack)
                        .into_iter()
                        .find(|&(start, end)| word_boundaries_ok(haystack, start, end))
                } else {
                    re.find(haystack)
                }
            }
        }
    }
}

fn literal_branch_find(
    haystack: &str,
    needle: &str,
    anchor_start: bool,
    anchor_end: bool,
    word_match: bool,
) -> Option<(usize, usize)> {
    if anchor_start && anchor_end {
        return (haystack == needle).then_some((0, haystack.len()));
    }
    if anchor_start {
        if !haystack.starts_with(needle) {
            return None;
        }
        let end = needle.len();
        if word_match && !word_boundaries_ok(haystack, 0, end) {
            return None;
        }
        return Some((0, end));
    }
    if anchor_end {
        if !haystack.ends_with(needle) {
            return None;
        }
        let start = haystack.len() - needle.len();
        let end = haystack.len();
        if word_match && !word_boundaries_ok(haystack, start, end) {
            return None;
        }
        return Some((start, end));
    }
    if !word_match {
        let start = haystack.find(needle)?;
        return Some((start, start + needle.len()));
    }
    for (start, _) in haystack.match_indices(needle) {
        let end = start + needle.len();
        if word_boundaries_ok(haystack, start, end) {
            return Some((start, end));
        }
    }
    None
}

fn word_boundaries_ok(line: &str, start: usize, end: usize) -> bool {
    let before_ok = line[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric() && c != '_');
    let after_ok = line[end..]
        .chars()
        .next()
        .is_none_or(|c| !c.is_alphanumeric() && c != '_');
    before_ok && after_ok
}

fn slice_original_match(line: &str, haystack: &str, start: usize, end: usize) -> String {
    if line.len() == haystack.len() {
        if let Some(s) = line.get(start..end) {
            return s.to_string();
        }
    }
    haystack.get(start..end).unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_match() {
        let re = Regex::compile_bre("hello").unwrap();
        assert!(re.is_match("say hello world"));
        assert!(!re.is_match("goodbye"));
    }

    // POSIX: the empty regex matches every line, which makes
    // `grep -c "" file` a common idiom for "count lines in file".
    // `posix-regex` returns zero matches for an empty pattern, so
    // the wrapper must short-circuit this case.
    #[test]
    fn empty_pattern_matches_every_line() {
        let re = Regex::compile_bre("").unwrap();
        assert!(re.is_match(""));
        assert!(re.is_match("anything"));
        assert!(re.is_match("line with content"));
    }

    // Regression: the agent harness uncovered that wasmsh's sed could
    // not match `\[section\]`.  POSIX BRE treats `[` as a literal when
    // escaped, so this must succeed.
    #[test]
    fn bre_escaped_brackets() {
        let re = Regex::compile_bre(r"\[section\]").unwrap();
        assert!(re.is_match("[section]"));
        assert!(re.is_match("prefix [section] suffix"));
        assert!(!re.is_match("section"));
    }

    // POSIX BRE: `[[]section]` is technically ambiguous — `[[` looks
    // like the start of a POSIX class expression (`[[:digit:]]` etc.),
    // so `posix-regex` rejects it.  The documented workaround in the
    // agent harness failure was wrong; the canonical form is either
    // `\[section\]` (tested above) or `[\[]section]`.  Document the
    // compile failure so regressions are caught if the upstream
    // behaviour changes.
    #[test]
    fn bre_class_start_bracket_is_ambiguous() {
        assert!(Regex::compile_bre("[[]section]").is_err());
    }

    #[test]
    fn char_class_range() {
        let re = Regex::compile_bre("[a-z][a-z]*").unwrap();
        assert!(re.is_match("XX abc YY"));
        let (s, e) = re.find("XX abc YY").unwrap();
        assert_eq!(&"XX abc YY"[s..e], "abc");
    }

    #[test]
    fn anchors_bre() {
        assert!(Regex::compile_bre("^foo").unwrap().is_match("foobar"));
        assert!(!Regex::compile_bre("^foo").unwrap().is_match("xfoobar"));
        assert!(Regex::compile_bre("foo$").unwrap().is_match("barfoo"));
        assert!(!Regex::compile_bre("foo$").unwrap().is_match("foobar"));
    }

    #[test]
    fn ere_alternation() {
        let re = Regex::compile_ere("foo|bar").unwrap();
        assert!(re.is_match("hello foo"));
        assert!(re.is_match("hello bar"));
        assert!(!re.is_match("hello baz"));
    }

    // POSIX BRE uses `\+`/`\?` as quantifiers; ERE uses bare `+`/`?`.
    #[test]
    fn bre_backslash_quantifiers() {
        let re = Regex::compile_bre(r"a\+").unwrap();
        assert!(re.is_match("baaa"));
        assert!(!re.is_match("b"));
    }

    #[test]
    fn ere_bare_quantifiers() {
        let re = Regex::compile_ere("a+").unwrap();
        assert!(re.is_match("baaa"));
        assert!(!re.is_match("b"));
    }

    // sed substitution semantics.
    #[test]
    fn replace_first_only() {
        let re = Regex::compile_bre("[0-9][0-9]*").unwrap();
        assert_eq!(re.replace("a 1 b 2", "X"), "a X b 2");
    }

    #[test]
    fn replace_all_matches() {
        let re = Regex::compile_bre("[0-9][0-9]*").unwrap();
        assert_eq!(re.replace_all("a 1 b 22", "X"), "a X b X");
    }

    #[test]
    fn replace_with_ampersand_backref() {
        let re = Regex::compile_bre("[0-9][0-9]*").unwrap();
        assert_eq!(re.replace_all("a 1 b 22", "[&]"), "a [1] b [22]");
    }

    // Regression: the exact sed substitution form the agent harness
    // exercised.  Must replace the bracketed literal with a new string.
    #[test]
    fn replace_literal_section_brackets() {
        let re = Regex::compile_bre(r"\[section\]").unwrap();
        assert_eq!(
            re.replace("[section]\nkey=value", "[SECRET]"),
            "[SECRET]\nkey=value"
        );
    }

    #[test]
    fn replace_nth_second_match() {
        let re = Regex::compile_bre("[0-9][0-9]*").unwrap();
        assert_eq!(re.replace_nth("a 1 b 2 c 3", "X", 2), "a 1 b X c 3");
        assert_eq!(re.replace_nth("a 1 b 2 c 3", "X", 3), "a 1 b 2 c X");
        // Out-of-range nth returns original.
        assert_eq!(re.replace_nth("a 1 b 2", "X", 5), "a 1 b 2");
    }

    #[test]
    fn find_iter_offsets_basic() {
        let re = Regex::compile_bre("[0-9][0-9]*").unwrap();
        let offsets = re.find_iter_offsets("a1 b22 c333");
        let matched: Vec<&str> = offsets.iter().map(|&(s, e)| &"a1 b22 c333"[s..e]).collect();
        assert_eq!(matched, vec!["1", "22", "333"]);
    }

    // Invalid patterns must surface as an Err so the caller can
    // decide whether to fall back to literal matching.  `posix-regex`
    // is lenient about unbalanced ERE groups (it accepts `(foo`
    // silently), so we test forms that it does reject.
    #[test]
    fn invalid_pattern_returns_error() {
        assert!(Regex::compile_bre("[").is_err());
        assert!(Regex::compile_bre("[abc").is_err());
        assert!(Regex::compile_bre(r"\").is_err());
        assert!(Regex::compile_bre("[[:nosuch:]]").is_err());
    }

    #[test]
    fn utf8_replace_and_find_do_not_panic_mid_codepoint() {
        let dot = Regex::compile_bre(".").unwrap();
        assert_eq!(dot.replace("中文", "X"), "X文");
        assert_eq!(dot.replace_all("中文", "X"), "XX");
        let offsets = dot.find_iter_offsets("中文");
        let parts: Vec<&str> = offsets.iter().map(|&(s, e)| &"中文"[s..e]).collect();
        assert_eq!(parts, vec!["中", "文"]);

        let start_anchor = Regex::compile_bre("^").unwrap();
        assert_eq!(start_anchor.replace("中文", "前缀:"), "前缀:中文");
        assert_eq!(start_anchor.replace_all("中文", "前缀:"), "前缀:中文");

        let lit = Regex::compile_bre("模板.*").unwrap();
        assert_eq!(lit.replace("文件-模板审计.docx", "已替换"), "文件-已替换");

        // Anchored leftmost search shifts subgroup captures relative to full subject.
        let anchored = Regex::compile_bre(r"中\(文\)$").unwrap();
        assert_eq!(anchored.replace("前中文", r"\1"), "前文");
    }

    #[test]
    fn grep_matcher_handles_ere_alternation_groups_word_and_only_matching() {
        let mixed = GrepMatcher::compile(
            &["家宽|宽带|IPS?LC|ISP"],
            GrepMatcherOptions {
                extended: true,
                fixed: false,
                ignore_case: true,
                word_match: false,
            },
        );
        assert!(mixed.is_match("美国静态家宽独享"));
        assert!(mixed.is_match("high-speed iplc route"));
        assert!(mixed.is_match("high-speed ipslc route"));
        assert!(mixed.is_match("双 isp 线路"));
        assert!(!mixed.is_match("ordinary unrelated line"));

        let grouped = GrepMatcher::compile(
            &[r"linux\.do.*(dots|astra|mcp|codex)"],
            GrepMatcherOptions {
                extended: true,
                fixed: false,
                ignore_case: true,
                word_match: false,
            },
        );
        assert!(grouped.is_match("https://linux.do/t/topic/123 Coding Tools MCP"));
        assert!(!grouped.is_match("https://linux.do/t/topic/123 nothing here"));
        assert!(!grouped.is_match("https://example.com/mcp"));

        // Pure CJK case-insensitive pattern does not need per-line lowercasing.
        let cjk = GrepMatcher::compile(
            &["家宽"],
            GrepMatcherOptions {
                extended: true,
                fixed: false,
                ignore_case: true,
                word_match: false,
            },
        );
        assert!(!cjk.needs_lowercase);
        assert!(cjk.is_match("美国静态家宽独享"));

        // `-w` must inspect later occurrences when the first occurrence is inside a longer word.
        let word = GrepMatcher::compile(
            &["foo"],
            GrepMatcherOptions {
                extended: false,
                fixed: false,
                ignore_case: false,
                word_match: true,
            },
        );
        assert!(word.is_match("foobar foo"));
        assert!(!word.is_match("foobar foobaz"));

        // `-o` selects the leftmost-longest match across ERE alternations.
        let alt = GrepMatcher::compile(
            &["foo|bar|foobar"],
            GrepMatcherOptions {
                extended: true,
                fixed: false,
                ignore_case: false,
                word_match: false,
            },
        );
        assert_eq!(alt.find_matches("xx bar foobar"), vec!["bar"]);
        assert_eq!(alt.find_matches("xx foobar bar"), vec!["foobar"]);
    }
}
