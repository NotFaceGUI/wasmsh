//! Pattern matching primitives: regex (`=~`), glob, and extglob.
//!
//! These are pure character-level pattern matchers with no runtime/state
//! dependencies. They are deliberately self-contained to avoid pulling a
//! regex crate into the `wasm32-unknown-unknown` and
//! `wasm32-unknown-emscripten` builds, and operate on Unicode scalar values
//! (`char`) so multi-byte UTF-8 text never slices mid-codepoint.
//!
//! Entry points:
//! - [`regex_match_with_captures`] — bash `=~` with `BASH_REMATCH` captures.
//! - [`glob_match_inner`] / [`glob_match_ext`] — shell globbing.
//! - [`extglob_match`] — `?(...)`, `*(...)`, `+(...)`, `@(...)`, `!(...)`.

/// Strip anchoring from a regex pattern, returning (core, `anchored_start`, `anchored_end`).
fn regex_strip_anchors(pattern: &str) -> (&str, bool, bool) {
    let anchored_start = pattern.starts_with('^');
    let anchored_end = pattern.ends_with('$') && !pattern.ends_with("\\$");
    let core = match (anchored_start, anchored_end) {
        (true, true) if pattern.len() >= 2 => &pattern[1..pattern.len() - 1],
        (true, _) => &pattern[1..],
        (_, true) => &pattern[..pattern.len() - 1],
        _ => pattern,
    };
    (core, anchored_start, anchored_end)
}

/// Check if a regex core has any special regex metacharacters.
fn has_regex_metachar(core: &str) -> bool {
    core.contains('.')
        || core.contains('+')
        || core.contains('*')
        || core.contains('?')
        || core.contains('[')
        || core.contains('(')
        || core.contains('|')
        || core.contains('\\')
}

/// Find match range for a literal pattern with anchoring.
fn literal_match_range(text: &str, core: &str, start: bool, end: bool) -> Option<(usize, usize)> {
    match (start, end) {
        (true, true) if text == core => Some((0, text.len())),
        (true, false) if text.starts_with(core) => Some((0, core.len())),
        (false, true) if text.ends_with(core) => Some((text.len() - core.len(), text.len())),
        (false, false) => text.find(core).map(|pos| (pos, pos + core.len())),
        _ => None,
    }
}

/// Regex match with capture group support.
///
/// Returns `Some(captures)` if the pattern matches, where `captures[0]` is the
/// full match and `captures[1..]` are the parenthesized subgroup matches.
/// Returns `None` if no match.
pub(crate) fn regex_match_with_captures(text: &str, pattern: &str) -> Option<Vec<String>> {
    let (core, anchored_start, anchored_end) = regex_strip_anchors(pattern);

    if !has_regex_metachar(core) {
        return regex_match_literal_with_captures(text, core, anchored_start, anchored_end);
    }

    let text_chars: Vec<char> = text.chars().collect();
    let core_chars: Vec<char> = core.chars().collect();
    regex_find_first_match(&text_chars, &core_chars, anchored_start, anchored_end)
}

fn regex_find_first_match(
    text: &[char],
    core: &[char],
    anchored_start: bool,
    anchored_end: bool,
) -> Option<Vec<String>> {
    let end = if anchored_start { 0 } else { text.len() };
    for start in 0..=end {
        if let Some(result) = regex_match_from_start(text, core, anchored_end, start) {
            return Some(result);
        }
    }
    None
}

fn regex_match_literal_with_captures(
    text: &str,
    core: &str,
    anchored_start: bool,
    anchored_end: bool,
) -> Option<Vec<String>> {
    literal_match_range(text, core, anchored_start, anchored_end)
        .map(|(s, e)| vec![text[s..e].to_string()])
}

fn regex_match_from_start(
    text: &[char],
    core: &[char],
    anchored_end: bool,
    start: usize,
) -> Option<Vec<String>> {
    let mut group_caps: Vec<(usize, usize)> = Vec::new();
    let end = regex_match_capturing(text, start, core, 0, anchored_end, &mut group_caps)?;
    Some(regex_build_capture_list(text, start, end, &group_caps))
}

fn regex_build_capture_list(
    text: &[char],
    start: usize,
    end: usize,
    group_caps: &[(usize, usize)],
) -> Vec<String> {
    let mut result = vec![text[start..end].iter().collect()];
    for &(gs, ge) in group_caps {
        result.push(text[gs..ge].iter().collect());
    }
    result
}

/// Backtracking regex matcher with capture group support.
/// Returns `Some(end_position)` on match, `None` on no match.
/// `captures` accumulates `(start, end)` char-index pairs for each parenthesized group.
fn regex_match_capturing(
    text: &[char],
    ti: usize,
    pat: &[char],
    pi: usize,
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    if pi >= pat.len() {
        return regex_check_end(ti, text.len(), must_end);
    }

    if pat[pi] == '(' {
        return regex_match_group(text, ti, pat, pi, must_end, captures);
    }

    regex_match_elem(text, ti, pat, pi, must_end, captures)
}

/// Check if end-of-pattern is valid given anchoring.
fn regex_check_end(ti: usize, text_len: usize, must_end: bool) -> Option<usize> {
    if must_end && ti < text_len {
        None
    } else {
        Some(ti)
    }
}

/// Handle a parenthesized group in the regex, dispatching by quantifier.
fn regex_match_group(
    text: &[char],
    ti: usize,
    pat: &[char],
    pi: usize,
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    let close = find_matching_paren_chars(pat, pi + 1)?;
    let inner = &pat[pi + 1..close];
    let rest = &pat[close + 1..];
    let (quant, after_quant_offset) = parse_group_quantifier(pat, close);
    let after_quant = &pat[after_quant_offset..];
    let alternatives = split_alternatives_chars(inner);

    regex_dispatch_group_quant(
        text,
        ti,
        rest,
        after_quant,
        must_end,
        captures,
        &alternatives,
        quant,
    )
}

fn parse_group_quantifier(pat: &[char], close: usize) -> (Option<char>, usize) {
    if close + 1 < pat.len() {
        match pat[close + 1] {
            q @ ('*' | '+' | '?') => (Some(q), close + 2),
            _ => (None, close + 1),
        }
    } else {
        (None, close + 1)
    }
}

#[allow(clippy::too_many_arguments)]
fn regex_dispatch_group_quant(
    text: &[char],
    ti: usize,
    rest: &[char],
    after_quant: &[char],
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    alternatives: &[Vec<char>],
    quant: Option<char>,
) -> Option<usize> {
    match quant {
        Some('+') => {
            regex_match_group_rep(text, ti, after_quant, must_end, captures, alternatives, 1)
        }
        Some('*') => {
            regex_match_group_rep(text, ti, after_quant, must_end, captures, alternatives, 0)
        }
        Some('?') => regex_match_group_opt(text, ti, after_quant, must_end, captures, alternatives),
        _ => regex_match_group_exact(text, ti, rest, must_end, captures, alternatives),
    }
}

/// Match a group with repetition quantifier (+ or *).
fn regex_match_group_rep(
    text: &[char],
    ti: usize,
    after: &[char],
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    alternatives: &[Vec<char>],
    min_reps: usize,
) -> Option<usize> {
    let save = captures.len();
    for end_pos in (ti..=text.len()).rev() {
        captures.truncate(save);
        if let Some(result) = regex_try_group_rep_at(
            text,
            ti,
            end_pos,
            after,
            must_end,
            captures,
            alternatives,
            min_reps,
            save,
        ) {
            return Some(result);
        }
    }
    captures.truncate(save);
    None
}

#[allow(clippy::too_many_arguments)]
fn regex_try_group_rep_at(
    text: &[char],
    ti: usize,
    end_pos: usize,
    after: &[char],
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    alternatives: &[Vec<char>],
    min_reps: usize,
    save: usize,
) -> Option<usize> {
    if !regex_match_group_repeated(text, ti, end_pos, alternatives, min_reps) {
        return None;
    }
    let final_end = regex_match_capturing(text, end_pos, after, 0, must_end, captures)?;
    captures.insert(save, (ti, end_pos));
    Some(final_end)
}

/// Match a group with `?` quantifier (zero or one).
fn regex_match_group_opt(
    text: &[char],
    ti: usize,
    after: &[char],
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    alternatives: &[Vec<char>],
) -> Option<usize> {
    let save = captures.len();
    // Try one
    if let Some(result) =
        regex_try_group_one_alt(text, ti, after, must_end, captures, alternatives, save)
    {
        return Some(result);
    }
    // Try zero
    captures.truncate(save);
    if let Some(final_end) = regex_match_capturing(text, ti, after, 0, must_end, captures) {
        captures.insert(save, (ti, ti));
        return Some(final_end);
    }
    captures.truncate(save);
    None
}

fn regex_try_group_one_alt(
    text: &[char],
    ti: usize,
    after: &[char],
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    alternatives: &[Vec<char>],
    save: usize,
) -> Option<usize> {
    for alt in alternatives {
        captures.truncate(save);
        if let Some(result) =
            regex_try_alt_then_continue(text, ti, alt, after, must_end, captures, save)
        {
            return Some(result);
        }
        captures.truncate(save);
    }
    None
}

fn regex_try_alt_then_continue(
    text: &[char],
    ti: usize,
    alt: &[char],
    after: &[char],
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    save: usize,
) -> Option<usize> {
    for end in (ti..=text.len()).rev() {
        captures.truncate(save);
        let mut inner_caps = Vec::new();
        if regex_match_capturing(&text[..end], ti, alt, 0, true, &mut inner_caps) == Some(end) {
            if let Some(final_end) = regex_match_capturing(text, end, after, 0, must_end, captures)
            {
                let trailing = captures.split_off(save);
                captures.push((ti, end));
                captures.extend(inner_caps);
                captures.extend(trailing);
                return Some(final_end);
            }
        }
    }
    None
}

/// Match a group exactly once (no quantifier).
fn regex_match_group_exact(
    text: &[char],
    ti: usize,
    rest: &[char],
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    alternatives: &[Vec<char>],
) -> Option<usize> {
    regex_try_group_one_alt(
        text,
        ti,
        rest,
        must_end,
        captures,
        alternatives,
        captures.len(),
    )
}

/// Parse a quantifier after a regex element.
fn parse_quantifier(pat: &[char], pos: usize) -> (Option<char>, usize) {
    if pos < pat.len() {
        match pat[pos] {
            q @ ('*' | '+' | '?') => (Some(q), pos + 1),
            _ => (None, pos),
        }
    } else {
        (None, pos)
    }
}

/// Match a single regex element (not a group) with optional quantifier.
fn regex_match_elem(
    text: &[char],
    ti: usize,
    pat: &[char],
    pi: usize,
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    let (elem_end, matches_fn) = parse_regex_elem(pat, pi);
    let (quant, after_quant) = parse_quantifier(pat, elem_end);

    match quant {
        Some(q @ ('*' | '+')) => regex_match_repeated_elem(
            text,
            ti,
            pat,
            after_quant,
            q,
            must_end,
            captures,
            &matches_fn,
        ),
        Some('?') => {
            regex_match_optional_elem(text, ti, pat, after_quant, must_end, captures, &matches_fn)
        }
        _ => regex_match_single_elem(text, ti, pat, elem_end, must_end, captures, &matches_fn),
    }
}

fn count_regex_matches(text: &[char], ti: usize, matches_fn: &dyn Fn(char) -> bool) -> usize {
    let mut count = 0;
    while ti + count < text.len() && matches_fn(text[ti + count]) {
        count += 1;
    }
    count
}

#[allow(clippy::too_many_arguments)]
fn regex_match_repeated_elem(
    text: &[char],
    ti: usize,
    pat: &[char],
    after_quant: usize,
    quant: char,
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    matches_fn: &dyn Fn(char) -> bool,
) -> Option<usize> {
    let min = usize::from(quant == '+');
    let count = count_regex_matches(text, ti, matches_fn);
    for c in (min..=count).rev() {
        if let Some(end) = regex_match_capturing(text, ti + c, pat, after_quant, must_end, captures)
        {
            return Some(end);
        }
    }
    None
}

fn regex_match_optional_elem(
    text: &[char],
    ti: usize,
    pat: &[char],
    after_quant: usize,
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    matches_fn: &dyn Fn(char) -> bool,
) -> Option<usize> {
    if ti < text.len() && matches_fn(text[ti]) {
        if let Some(end) = regex_match_capturing(text, ti + 1, pat, after_quant, must_end, captures)
        {
            return Some(end);
        }
    }
    regex_match_capturing(text, ti, pat, after_quant, must_end, captures)
}

fn regex_match_single_elem(
    text: &[char],
    ti: usize,
    pat: &[char],
    elem_end: usize,
    must_end: bool,
    captures: &mut Vec<(usize, usize)>,
    matches_fn: &dyn Fn(char) -> bool,
) -> Option<usize> {
    if ti < text.len() && matches_fn(text[ti]) {
        regex_match_capturing(text, ti + 1, pat, elem_end, must_end, captures)
    } else {
        None
    }
}

/// Inner helper to find end position of a pattern match.
fn regex_try_match_inner(text: &[char], ti: usize, pat: &[char], pi: usize) -> Option<usize> {
    if pi >= pat.len() {
        return Some(ti);
    }
    if pat[pi] == '(' {
        return regex_try_match_group(text, ti, pat, pi);
    }
    let (elem_end, matches_fn) = parse_regex_elem(pat, pi);
    let (quant, after_quant) = parse_quantifier(pat, elem_end);
    regex_try_apply_quant(text, ti, pat, elem_end, after_quant, quant, &matches_fn)
}

/// Handle a group in `regex_try_match_inner`.
fn regex_try_match_group(text: &[char], ti: usize, pat: &[char], pi: usize) -> Option<usize> {
    let close = find_matching_paren_chars(pat, pi + 1)?;
    let inner = &pat[pi + 1..close];
    let rest = &pat[close + 1..];
    let alternatives = split_alternatives_chars(inner);
    for alt in &alternatives {
        if let Some(end) = regex_try_alt_and_rest(text, ti, alt, rest) {
            return Some(end);
        }
    }
    None
}

fn regex_try_alt_and_rest(text: &[char], ti: usize, alt: &[char], rest: &[char]) -> Option<usize> {
    let after_alt = regex_try_match_inner(text, ti, alt, 0)?;
    regex_try_match_inner(text, after_alt, rest, 0)
}

/// Apply quantifier logic for `regex_try_match_inner`.
fn regex_try_apply_quant(
    text: &[char],
    ti: usize,
    pat: &[char],
    elem_end: usize,
    after_quant: usize,
    quant: Option<char>,
    matches_fn: &dyn Fn(char) -> bool,
) -> Option<usize> {
    match quant {
        Some(q @ ('*' | '+')) => {
            regex_try_match_repeated_elem(text, ti, pat, after_quant, q, matches_fn)
        }
        Some('?') => regex_try_match_optional_elem(text, ti, pat, after_quant, matches_fn),
        _ => regex_try_match_single_elem(text, ti, pat, elem_end, matches_fn),
    }
}

fn regex_try_match_repeated_elem(
    text: &[char],
    ti: usize,
    pat: &[char],
    after_quant: usize,
    quant: char,
    matches_fn: &dyn Fn(char) -> bool,
) -> Option<usize> {
    let min = usize::from(quant == '+');
    let count = count_regex_matches(text, ti, matches_fn);
    for c in (min..=count).rev() {
        if let Some(end) = regex_try_match_inner(text, ti + c, pat, after_quant) {
            return Some(end);
        }
    }
    None
}

fn regex_try_match_optional_elem(
    text: &[char],
    ti: usize,
    pat: &[char],
    after_quant: usize,
    matches_fn: &dyn Fn(char) -> bool,
) -> Option<usize> {
    if ti < text.len() && matches_fn(text[ti]) {
        if let Some(end) = regex_try_match_inner(text, ti + 1, pat, after_quant) {
            return Some(end);
        }
    }
    regex_try_match_inner(text, ti, pat, after_quant)
}

fn regex_try_match_single_elem(
    text: &[char],
    ti: usize,
    pat: &[char],
    elem_end: usize,
    matches_fn: &dyn Fn(char) -> bool,
) -> Option<usize> {
    if ti < text.len() && matches_fn(text[ti]) {
        regex_try_match_inner(text, ti + 1, pat, elem_end)
    } else {
        None
    }
}

/// Check if alternatives can be matched repeatedly to fill `text[start..end]`.
fn regex_match_group_repeated(
    text: &[char],
    start: usize,
    end: usize,
    alternatives: &[Vec<char>],
    min_reps: usize,
) -> bool {
    if start == end {
        return min_reps == 0;
    }
    if start > end {
        return false;
    }
    for alt in alternatives {
        if regex_group_repetition_matches(text, start, end, alternatives, min_reps, alt) {
            return true;
        }
    }
    false
}

fn regex_group_repetition_matches(
    text: &[char],
    start: usize,
    end: usize,
    alternatives: &[Vec<char>],
    min_reps: usize,
    alt: &[char],
) -> bool {
    let Some(after) = regex_try_match_inner(text, start, alt, 0) else {
        return false;
    };
    if after <= start || after > end {
        return false;
    }
    if after == end && min_reps <= 1 {
        return true;
    }
    regex_match_group_repeated(text, after, end, alternatives, min_reps.saturating_sub(1))
}

/// Find matching `)` for a `(` in a char pattern, handling nesting.
fn find_matching_paren_chars(pat: &[char], start: usize) -> Option<usize> {
    let mut depth = 1;
    let mut i = start;
    while i < pat.len() {
        if pat[i] == '\\' {
            i += 2;
            continue;
        }
        if pat[i] == '(' {
            depth += 1;
        } else if pat[i] == ')' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Split a char pattern by `|` at the top level (not inside nested parens).
fn split_alternatives_chars(pat: &[char]) -> Vec<Vec<char>> {
    let mut alternatives = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < pat.len() {
        if pat[i] == '\\' && i + 1 < pat.len() {
            current.push(pat[i]);
            current.push(pat[i + 1]);
            i += 2;
            continue;
        }
        split_alt_classify_char(pat[i], &mut depth, &mut current, &mut alternatives);
        i += 1;
    }
    alternatives.push(current);
    alternatives
}

fn split_alt_classify_char(
    ch: char,
    depth: &mut i32,
    current: &mut Vec<char>,
    alternatives: &mut Vec<Vec<char>>,
) {
    match ch {
        '(' => {
            *depth += 1;
            current.push(ch);
        }
        ')' => {
            *depth -= 1;
            current.push(ch);
        }
        '|' if *depth == 0 => {
            alternatives.push(std::mem::take(current));
        }
        _ => {
            current.push(ch);
        }
    }
}

/// Parse one regex element at position `pi`, return (`end_pos`, `match_fn`).
/// An element is: `.`, `[class]`, an escaped char, or a literal char.
fn parse_regex_elem(pat: &[char], pi: usize) -> (usize, Box<dyn Fn(char) -> bool>) {
    match pat[pi] {
        '.' => (pi + 1, Box::new(|_: char| true)),
        '[' => parse_regex_char_class(pat, pi),
        '\\' if pi + 1 < pat.len() => {
            let escaped = pat[pi + 1];
            (pi + 2, Box::new(move |c: char| c == escaped))
        }
        ch => (pi + 1, Box::new(move |c: char| c == ch)),
    }
}

fn parse_regex_char_class(pat: &[char], pi: usize) -> (usize, Box<dyn Fn(char) -> bool>) {
    let mut i = pi + 1;
    let negate = i < pat.len() && (pat[i] == '^' || pat[i] == '!');
    if negate {
        i += 1;
    }
    let mut ranges: Vec<(char, char)> = Vec::new();
    while i < pat.len() && pat[i] != ']' {
        if i + 2 < pat.len() && pat[i + 1] == '-' && pat[i + 2] != ']' {
            ranges.push((pat[i], pat[i + 2]));
            i += 3;
        } else {
            ranges.push((pat[i], pat[i]));
            i += 1;
        }
    }
    let end = if i < pat.len() { i + 1 } else { i };
    (
        end,
        Box::new(move |c: char| regex_char_class_matches(&ranges, negate, c)),
    )
}

fn regex_char_class_matches(ranges: &[(char, char)], negate: bool, c: char) -> bool {
    let found = ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi);
    if negate {
        !found
    } else {
        found
    }
}

/// Match a glob character class `[...]` at position `pi` (just past the `[`).
/// Returns `(new_pi, matched)` where `new_pi` is past the `]`.
fn glob_match_char_class(pattern: &[char], mut pi: usize, ch: char) -> (usize, bool) {
    let negate = pi < pattern.len() && (pattern[pi] == '!' || pattern[pi] == '^');
    if negate {
        pi += 1;
    }
    let mut matched = false;
    let mut first = true;
    while pi < pattern.len() && (first || pattern[pi] != ']') {
        first = false;
        let (next_pi, item_matched) = glob_match_char_class_item(pattern, pi, ch);
        matched |= item_matched;
        pi = next_pi;
    }
    if pi < pattern.len() && pattern[pi] == ']' {
        pi += 1;
    }
    (pi, matched != negate)
}

fn glob_match_char_class_item(pattern: &[char], pi: usize, ch: char) -> (usize, bool) {
    if pi + 2 < pattern.len() && pattern[pi + 1] == '-' {
        let lo = pattern[pi];
        let hi = pattern[pi + 2];
        return (pi + 3, ch >= lo && ch <= hi);
    }
    (pi + 1, pattern[pi] == ch)
}

enum GlobPatternStep {
    Consume(usize),
    Star,
    Class(usize, bool),
    Mismatch,
}

fn glob_step(pattern: &[char], pi: usize, ch: char) -> GlobPatternStep {
    if pi >= pattern.len() {
        return GlobPatternStep::Mismatch;
    }

    match pattern[pi] {
        '?' => GlobPatternStep::Consume(pi + 1),
        '*' => GlobPatternStep::Star,
        '[' => {
            let (new_pi, matched) = glob_match_char_class(pattern, pi + 1, ch);
            GlobPatternStep::Class(new_pi, matched)
        }
        // A backslash quotes the next pattern char, so `\*` matches a literal
        // asterisk. A trailing backslash stands for itself.
        '\\' if pi + 1 < pattern.len() => {
            if pattern[pi + 1] == ch {
                GlobPatternStep::Consume(pi + 2)
            } else {
                GlobPatternStep::Mismatch
            }
        }
        literal if literal == ch => GlobPatternStep::Consume(pi + 1),
        _ => GlobPatternStep::Mismatch,
    }
}

fn glob_backtrack(pi: &mut usize, ni: &mut usize, star_pi: usize, star_ni: &mut usize) -> bool {
    if star_pi == usize::MAX {
        return false;
    }

    *pi = star_pi + 1;
    *star_ni += 1;
    *ni = *star_ni;
    true
}

/// Core glob pattern matching (character-level).
///
/// Supports `*` (any sequence), `?` (one char), and `[abc]` (character class).
pub(crate) fn glob_match_inner(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    glob_match_chars(&p, &n)
}

fn glob_match_chars(pattern: &[char], name: &[char]) -> bool {
    let mut pi = 0;
    let mut ni = 0;
    let mut star_pi = usize::MAX;
    let mut star_ni = usize::MAX;

    while ni < name.len() {
        match glob_step(pattern, pi, name[ni]) {
            GlobPatternStep::Star => {
                star_pi = pi;
                star_ni = ni;
                pi += 1;
            }
            GlobPatternStep::Consume(new_pi) | GlobPatternStep::Class(new_pi, true) => {
                pi = new_pi;
                ni += 1;
            }
            GlobPatternStep::Class(_, false) | GlobPatternStep::Mismatch => {
                if !glob_backtrack(&mut pi, &mut ni, star_pi, &mut star_ni) {
                    return false;
                }
            }
        }
    }

    // Consume trailing stars
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }

    pi == pattern.len()
}

/// Extended glob matching with dotglob and extglob support.
pub(crate) fn glob_match_ext(pattern: &str, name: &str, dotglob: bool, extglob: bool) -> bool {
    // Don't match hidden files unless dotglob is enabled or pattern starts with '.'
    if name.starts_with('.') && !pattern.starts_with('.') && !dotglob {
        return false;
    }
    if extglob && has_extglob_pattern(pattern) {
        return extglob_match(pattern, name);
    }
    glob_match_inner(pattern, name)
}

/// Check if a pattern contains extglob operators: `?(`, `*(`, `+(`, `@(`, `!(`.
pub(crate) fn has_extglob_pattern(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i + 1] == b'(' && matches!(bytes[i], b'?' | b'*' | b'+' | b'@' | b'!') {
            return true;
        }
    }
    false
}

/// Match a name against an extglob pattern.
///
/// Supports: `?(pat|pat)`, `*(pat|pat)`, `+(pat|pat)`, `@(pat|pat)`, `!(pat|pat)`.
/// Non-extglob portions are handled by regular glob matching.
pub fn extglob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    extglob_match_recursive(&p, &n)
}

fn extglob_match_recursive(pattern: &[char], name: &[char]) -> bool {
    // Find the first extglob operator
    let Some((pi, op, close)) = find_extglob_operator(pattern) else {
        return glob_match_chars(pattern, name);
    };

    let open = pi + 2;
    let alternatives = split_alternatives(&pattern[open..close]);
    let prefix = &pattern[..pi];
    let suffix = &pattern[close + 1..];

    match op {
        '@' | '?' => extglob_match_at_or_opt(op, prefix, &alternatives, suffix, name),
        '*' => extglob_star(prefix, &alternatives, suffix, name, 0),
        '+' => extglob_plus(prefix, &alternatives, suffix, name, 0),
        '!' => extglob_match_negate(prefix, &alternatives, suffix, name),
        _ => unreachable!(),
    }
}

/// Find the first extglob operator in a pattern, returning (position, operator, `close_paren`).
fn find_extglob_operator(pattern: &[char]) -> Option<(usize, char, usize)> {
    let mut pi = 0;
    while pi < pattern.len() {
        if pi + 1 < pattern.len()
            && pattern[pi + 1] == '('
            && matches!(pattern[pi], '?' | '*' | '+' | '@' | '!')
        {
            if let Some(close) = find_matching_paren(pattern, pi + 2) {
                return Some((pi, pattern[pi], close));
            }
        }
        pi += 1;
    }
    None
}

/// Build a combined pattern from prefix + alt + suffix.
fn build_combined(prefix: &[char], mid: &[char], suffix: &[char]) -> Vec<char> {
    let mut combined = Vec::with_capacity(prefix.len() + mid.len() + suffix.len());
    combined.extend_from_slice(prefix);
    combined.extend_from_slice(mid);
    combined.extend_from_slice(suffix);
    combined
}

/// Handle `@(...)` (exactly one) and `?(...)` (zero or one) extglob patterns.
fn extglob_match_at_or_opt(
    op: char,
    prefix: &[char],
    alternatives: &[Vec<char>],
    suffix: &[char],
    name: &[char],
) -> bool {
    // For `?`, try zero first
    if op == '?' && extglob_match_recursive(&build_combined(prefix, &[], suffix), name) {
        return true;
    }
    // Try each alternative exactly once
    for alt in alternatives {
        if extglob_match_recursive(&build_combined(prefix, alt, suffix), name) {
            return true;
        }
    }
    false
}

/// Handle `!(...)` extglob pattern: matches if no alternative matches.
fn extglob_match_negate(
    prefix: &[char],
    alternatives: &[Vec<char>],
    suffix: &[char],
    name: &[char],
) -> bool {
    for alt in alternatives {
        if extglob_match_recursive(&build_combined(prefix, alt, suffix), name) {
            return false;
        }
    }
    let wildcard = build_combined(prefix, &['*'], suffix);
    glob_match_chars(&wildcard, name)
}

/// Try zero or more repetitions of alternatives for `*(...)`.
fn extglob_star(
    prefix: &[char],
    alternatives: &[Vec<char>],
    suffix: &[char],
    name: &[char],
    depth: u32,
) -> bool {
    if depth > 20 {
        return false;
    }
    // Try zero repetitions
    if extglob_match_recursive(&build_combined(prefix, &[], suffix), name) {
        return true;
    }
    // Try one repetition followed by zero or more
    extglob_try_extend(prefix, alternatives, suffix, name, depth)
}

fn extglob_try_extend(
    prefix: &[char],
    alternatives: &[Vec<char>],
    suffix: &[char],
    name: &[char],
    depth: u32,
) -> bool {
    let prefix_len = prefix.len();
    for alt in alternatives {
        let new_prefix = build_combined(prefix, alt, &[]);
        if new_prefix.len() > prefix_len
            && extglob_star(&new_prefix, alternatives, suffix, name, depth + 1)
        {
            return true;
        }
    }
    false
}

/// Try one or more repetitions of alternatives for `+(...)`.
fn extglob_plus(
    prefix: &[char],
    alternatives: &[Vec<char>],
    suffix: &[char],
    name: &[char],
    depth: u32,
) -> bool {
    if depth > 20 {
        return false;
    }
    for alt in alternatives {
        let new_prefix = build_combined(prefix, alt, &[]);
        if extglob_star(&new_prefix, alternatives, suffix, name, depth + 1) {
            return true;
        }
    }
    false
}

/// Find the matching `)` for a `(` at position `open` (character after `(`).
fn find_matching_paren(pattern: &[char], open: usize) -> Option<usize> {
    let mut depth: u32 = 1;
    let mut i = open;
    while i < pattern.len() {
        if pattern[i] == '(' {
            depth += 1;
        } else if pattern[i] == ')' {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Split alternatives by `|` at the top level (not inside nested parens).
fn split_alternatives(pat: &[char]) -> Vec<Vec<char>> {
    let mut result = Vec::new();
    let mut current = Vec::new();
    let mut depth: u32 = 0;
    for &c in pat {
        if c == '(' {
            depth += 1;
            current.push(c);
        } else if c == ')' {
            depth -= 1;
            current.push(c);
        } else if c == '|' && depth == 0 {
            result.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    result.push(current);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_regex_captures_do_not_panic() {
        assert_eq!(
            regex_match_with_captures("中文", "."),
            Some(vec!["中".to_string()])
        );
        assert_eq!(
            regex_match_with_captures(
                "Y3xP8BW1-模板审计工作方案.docx",
                r"^([A-Za-z0-9]+)-(.+)\.docx$"
            ),
            Some(vec![
                "Y3xP8BW1-模板审计工作方案.docx".to_string(),
                "Y3xP8BW1".to_string(),
                "模板审计工作方案".to_string(),
            ])
        );
        assert_eq!(
            regex_match_with_captures("模板", "^(..)$"),
            Some(vec!["模板".to_string(), "模板".to_string()])
        );
    }

    #[test]
    fn utf8_glob_and_extglob_match_characters() {
        assert!(glob_match_inner("模板?.docx", "模板甲.docx"));
        assert!(!glob_match_inner("模板?.docx", "模板甲乙.docx"));
        assert!(glob_match_inner("[中文].txt", "中.txt"));
        assert!(extglob_match("模板@(审计|报告).docx", "模板审计.docx"));
        assert!(!extglob_match("模板@(审计|报告).docx", "模板方案.docx"));
    }
}
