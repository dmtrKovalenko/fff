use super::{GrepMatch, LiteralFilter, MAX_BYTES, MAX_LINES, NeedleFinder};
use crate::simd_string_utils::memmem;
use std::sync::{Arc, OnceLock};

pub(crate) enum CachedLines {
    FirstLine(Box<[u8]>),
    SingleLine(Box<[u8]>),
    Matching {
        saved: Arc<LineMatches>,
        absent: OnceLock<Box<[u8]>>,
    },
}

pub(crate) struct LineMatches {
    insensitive: bool,
    needle: Box<[u8]>,
    second: Option<Box<[u8]>>,
    context: usize,
    lines: Lines,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Lines {
    pub(super) bytes: Vec<u8>,
    pub(super) positions: Vec<(u64, u64)>,
    pub(super) complete: bool,
}

impl CachedLines {
    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::FirstLine(bytes) | Self::SingleLine(bytes) => bytes,
            Self::Matching { saved, .. } => &saved.lines.bytes,
        }
    }

    pub(super) fn new(filter: &LiteralFilter, mut lines: Lines) -> Self {
        lines.bytes.shrink_to_fit();
        let empty = lines.bytes.is_empty();
        let make = || {
            Arc::new(LineMatches {
                needle: filter.finder.needle().into(),
                second: filter.second.as_ref().map(|word| word.needle().into()),
                context: filter.context,
                insensitive: matches!(filter.finder, NeedleFinder::CaseInsensitive(_)),
                lines,
            })
        };
        // Files with no candidate lines share one immutable result. Later misses are per file.
        let saved = if empty {
            Arc::clone(filter.missing.get_or_init(make))
        } else {
            make()
        };
        Self::Matching {
            saved,
            absent: OnceLock::new(),
        }
    }

    pub(crate) fn search(
        &self,
        filter: &LiteralFilter,
        search: &mut impl FnMut(&[u8]) -> Vec<GrepMatch>,
    ) -> Option<Vec<GrepMatch>> {
        let finder = filter.finder;
        match self {
            Self::SingleLine(bytes) => {
                use super::super::sink::{
                    MAX_LINE_DISPLAY_LEN, display_text, truncate_display_bytes,
                };
                if !filter.plain {
                    return None;
                }
                // Never match across the gap between these two fragments.
                let (prefix, fragment) = bytes.split_at(MAX_LINE_DISPLAY_LEN + 1);
                let visible = search(prefix);
                if !visible.is_empty() {
                    return Some(visible);
                }
                let mut hidden = search(fragment);
                let [hit] = hidden.as_mut_slice() else {
                    return None;
                };
                hit.line_content = display_text(truncate_display_bytes(prefix));
                hit.match_byte_offsets.clear();
                hit.col = 0;
                Some(hidden)
            }
            Self::FirstLine(first) => {
                (filter.first_line && finder.find(first).is_none()).then(Vec::new)
            }
            Self::Matching { saved, absent } => {
                let LineMatches {
                    insensitive,
                    needle,
                    second,
                    context,
                    lines,
                } = &**saved;
                if let Some(word) = absent.get()
                    && memmem::find(finder.needle(), word).is_some()
                {
                    return Some(Vec::new());
                }
                if second.is_some()
                    && second.as_deref() != filter.second.as_ref().map(memmem::Finder::needle)
                {
                    return None;
                }
                if filter.context > *context && !lines.bytes.is_empty() {
                    return None;
                }
                // Any match for a more specific literal must also contain the cached literal.
                if *insensitive {
                    memmem::find(finder.needle(), needle)?;
                } else if let NeedleFinder::CaseSensitive(current) = finder {
                    memchr::memmem::find(current.needle(), needle)?;
                } else {
                    return None;
                }
                lines.run(filter, search)
            }
        }
    }

    // Keep the previous context when the next term's prefix is absent even ignoring case.
    pub(crate) fn remember_miss(&self, filter: &LiteralFilter, bytes: &[u8]) -> bool {
        let Self::Matching { absent, .. } = self else {
            return false;
        };
        let Some(mut word) = filter.finder.needle().first_chunk::<4>().copied() else {
            return false;
        };
        if absent.get().is_some() {
            return false;
        }
        word.make_ascii_lowercase();
        if memmem::find(bytes, &word).is_some() {
            return false;
        }
        // If another reader won, both searches still proved a miss.
        let _ = absent.set(word.into());
        true
    }

    // A miss restricted to one spelling or a second literal cannot rule out later queries.
    pub(crate) fn remember_scan_miss(&self, next: &Self) -> bool {
        if let Self::Matching { absent, .. } = self
            && absent.get().is_none()
            && let Self::Matching { saved, .. } = next
            && saved.insensitive
            && saved.second.is_none()
            && saved.lines.bytes.is_empty()
        {
            let _ = absent.set(saved.needle.clone());
            return true;
        }
        false
    }

    pub(crate) fn has_context(&self) -> bool {
        matches!(self, Self::Matching { saved, .. } if saved.context > 0 && !saved.lines.bytes.is_empty())
    }

    pub(crate) fn should_cache_file(&self, filter: Option<&LiteralFilter>) -> bool {
        // Keep only candidate lines as the user backspaces through the previous search.
        matches!(self, Self::Matching { saved, .. }
            if (saved.lines.bytes.is_empty() || saved.context != 0)
            && filter.is_none_or(|q| q.limit.is_some() && q.finder.find(&saved.needle).is_none()))
    }
}

impl Lines {
    pub(super) fn append(
        &mut self,
        bytes: &[u8],
        offset: u64,
        mut number: u64,
        context: usize,
    ) -> Option<u64> {
        if self.bytes.len() + bytes.len() > MAX_BYTES {
            return None;
        }
        let mut at = 0;
        while at < bytes.len() {
            if self.positions.len() == MAX_LINES {
                return None;
            }
            number += 1;
            self.positions.push((offset + at as u64, number));
            if context == 0 {
                break;
            }
            let Some(pos) = memchr::memchr(b'\n', &bytes[at..]) else {
                break;
            };
            at += pos + 1;
        }
        self.bytes.extend_from_slice(bytes);
        Some(number)
    }

    pub(super) fn run(
        &self,
        filter: &LiteralFilter,
        search: &mut impl FnMut(&[u8]) -> Vec<GrepMatch>,
    ) -> Option<Vec<GrepMatch>> {
        if self.bytes.is_empty() {
            return Some(Vec::new());
        }
        let cap = filter.limit?;
        if !self.complete && (cap == 0 || cap > self.positions.len()) {
            return None;
        }
        let mut matches = search(&self.bytes);
        if !self.complete {
            // A narrower term can hit the trailing context, which lacks context of its own.
            let through = self.positions.len().saturating_sub(filter.context);
            if matches.len() < cap || matches.last()?.line_number > through as u64 {
                return None;
            }
        }
        for hit in &mut matches {
            (hit.byte_offset, hit.line_number) = *self
                .positions
                .get((hit.line_number.checked_sub(1)?) as usize)?;
        }
        Some(matches)
    }
}
