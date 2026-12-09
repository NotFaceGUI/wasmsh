//! Streaming `grep` stage: POSIX BRE/ERE matching, context windows, counts.
//!
//! Argument parsing (`parse_streaming_grep_stage`) lives in the parent module;
//! this file owns the stage types, the line-matching primitives, and the
//! `GrepStreamReader` that drives match output with `-A`/`-B`/`-c`/`-q`
//! semantics.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Read;
use std::rc::Rc;

use wasmsh_utils::{GrepMatcher, GrepMatcherOptions};

use crate::{streaming_read_next_line, take_pending_output};

#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct StreamingGrepFlags {
    pub(crate) ignore_case: bool,
    pub(crate) invert: bool,
    pub(crate) count_only: bool,
    pub(crate) show_line_numbers: bool,
    pub(crate) files_only: bool,
    pub(crate) word_match: bool,
    pub(crate) only_matching: bool,
    pub(crate) quiet: bool,
    pub(crate) extended: bool,
    pub(crate) fixed: bool,
    pub(crate) after_context: usize,
    pub(crate) before_context: usize,
    pub(crate) max_count: Option<usize>,
    pub(crate) show_filename: Option<bool>,
}

#[derive(Clone, Debug)]
pub(crate) struct StreamingGrepStage {
    pub(crate) flags: StreamingGrepFlags,
    pub(crate) patterns: Vec<String>,
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum StreamingGrepStep {
    Advance(usize),
    NotMatched,
}

fn emit_streaming_grep_one(
    output: &mut Vec<u8>,
    line: &str,
    line_num: usize,
    flags: &StreamingGrepFlags,
    matcher: &GrepMatcher,
) {
    let mut prefix = String::new();
    if flags.show_filename == Some(true) {
        prefix.push_str("(standard input):");
    }
    if flags.show_line_numbers {
        use std::fmt::Write;
        let _ = write!(prefix, "{line_num}:");
    }
    if flags.only_matching {
        for matched in matcher.find_matches(line) {
            output.extend_from_slice(prefix.as_bytes());
            output.extend_from_slice(matched.as_bytes());
            output.push(b'\n');
        }
    } else {
        output.extend_from_slice(prefix.as_bytes());
        output.extend_from_slice(line.as_bytes());
        output.push(b'\n');
    }
}

#[allow(clippy::struct_excessive_bools)]
pub(crate) struct GrepStreamReader<R> {
    inner: R,
    stage: StreamingGrepStage,
    matcher: GrepMatcher,
    status: Rc<RefCell<i32>>,
    input_pending: Vec<u8>,
    output_pending: Vec<u8>,
    output_offset: usize,
    finished: bool,
    match_count: u64,
    found: bool,
    remaining_after: usize,
    printed_separator: bool,
    before_buf: VecDeque<(usize, String)>,
    line_num: usize,
    emitted_count_summary: bool,
}

impl<R> GrepStreamReader<R> {
    pub(crate) fn new(inner: R, stage: StreamingGrepStage, status: Rc<RefCell<i32>>) -> Self {
        let matcher = GrepMatcher::compile_strings(
            &stage.patterns,
            GrepMatcherOptions {
                extended: stage.flags.extended,
                fixed: stage.flags.fixed,
                ignore_case: stage.flags.ignore_case,
                word_match: stage.flags.word_match,
            },
        );
        Self {
            inner,
            stage,
            matcher,
            status,
            input_pending: Vec::new(),
            output_pending: Vec::new(),
            output_offset: 0,
            finished: false,
            match_count: 0,
            found: false,
            remaining_after: 0,
            printed_separator: false,
            before_buf: VecDeque::new(),
            line_num: 0,
            emitted_count_summary: false,
        }
    }

    fn emit_count_summary(&mut self) {
        if self.stage.flags.count_only && !self.stage.flags.quiet && !self.emitted_count_summary {
            if self.stage.flags.show_filename == Some(true) {
                self.output_pending.extend_from_slice(
                    format!("(standard input):{}\n", self.match_count).as_bytes(),
                );
            } else {
                self.output_pending
                    .extend_from_slice(format!("{}\n", self.match_count).as_bytes());
            }
            self.emitted_count_summary = true;
        }
    }
}

impl<R: Read> Read for GrepStreamReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let copied =
                take_pending_output(&mut self.output_pending, &mut self.output_offset, buf);
            if copied > 0 {
                return Ok(copied);
            }
            if self.finished {
                return Ok(0);
            }
            self.pump_one_line()?;
        }
    }
}

impl<R: Read> GrepStreamReader<R> {
    fn pump_one_line(&mut self) -> std::io::Result<()> {
        let Some((line, _had_newline)) =
            streaming_read_next_line(&mut self.inner, &mut self.input_pending)?
        else {
            self.emit_count_summary();
            if !self.found {
                *self.status.borrow_mut() = 1;
            }
            self.finished = true;
            return Ok(());
        };
        self.line_num += 1;
        if self.matcher.is_match(&line) != self.stage.flags.invert {
            self.on_match(&line);
        } else {
            self.on_nonmatch(line);
        }
        Ok(())
    }

    fn on_match(&mut self, line: &str) {
        self.found = true;
        *self.status.borrow_mut() = 0;
        self.match_count += 1;

        if self.stage.flags.quiet || self.stage.flags.files_only {
            self.check_max_count();
            return;
        }

        if !self.stage.flags.count_only {
            self.flush_before_context();
            emit_streaming_grep_one(
                &mut self.output_pending,
                line,
                self.line_num,
                &self.stage.flags,
                &self.matcher,
            );
            self.remaining_after = self.stage.flags.after_context;
            self.printed_separator = true;
        }

        if self.should_stop_for_max_count() {
            self.emit_count_summary();
            self.finished = true;
        }
    }

    fn on_nonmatch(&mut self, line: String) {
        if self.remaining_after > 0 && !self.stage.flags.count_only {
            emit_streaming_grep_one(
                &mut self.output_pending,
                &line,
                self.line_num,
                &self.stage.flags,
                &self.matcher,
            );
            self.remaining_after -= 1;
            return;
        }
        if self.stage.flags.before_context > 0 {
            self.before_buf.push_back((self.line_num, line));
            if self.before_buf.len() > self.stage.flags.before_context {
                self.before_buf.pop_front();
            }
        }
    }

    fn flush_before_context(&mut self) {
        if self.stage.flags.before_context == 0 || self.before_buf.is_empty() {
            self.before_buf.clear();
            return;
        }
        if self.printed_separator {
            self.output_pending.extend_from_slice(b"--\n");
        }
        for (before_line_num, before_line) in &self.before_buf {
            emit_streaming_grep_one(
                &mut self.output_pending,
                before_line,
                *before_line_num,
                &self.stage.flags,
                &self.matcher,
            );
        }
        self.before_buf.clear();
    }

    fn should_stop_for_max_count(&self) -> bool {
        self.stage
            .flags
            .max_count
            .is_some_and(|m| self.match_count >= m as u64)
    }

    fn check_max_count(&mut self) {
        if self.should_stop_for_max_count() {
            self.finished = true;
        }
    }
}
