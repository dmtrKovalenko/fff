use crate::{Plan, search::PatternMatcher};
use fff_search::FileItem;
use grep::matcher::{Match, Matcher, NoCaptures, NoError};
use grep::regex::RegexMatcher;
use std::path::Path;

pub(crate) struct LineMatcher<'a> {
    plan: &'a Plan,
    regex: &'a RegexMatcher,
    declaration: Option<FileItem>,
}

impl Plan {
    pub(crate) fn matcher<'a>(
        &'a self,
        matcher: &'a PatternMatcher,
        path: &Path,
    ) -> Option<LineMatcher<'a>> {
        if !self.definitions && self.fuzzy.is_none() {
            return None;
        }
        let declaration = self.definitions.then(|| {
            FileItem::new_from_walk_bytes(path, path.as_os_str().as_encoded_bytes(), 0, None, 0, 0)
                .0
        });
        match matcher {
            PatternMatcher::RustRegex(regex) => Some(LineMatcher {
                plan: self,
                regex,
                declaration,
            }),
            #[cfg(feature = "pcre2")]
            PatternMatcher::PCRE2(_) => None,
        }
    }
}

impl Matcher for LineMatcher<'_> {
    type Captures = NoCaptures;
    type Error = NoError;

    fn new_captures(&self) -> Result<NoCaptures, NoError> {
        Ok(NoCaptures::new())
    }

    fn find_at(&self, bytes: &[u8], at: usize) -> Result<Option<Match>, NoError> {
        // The printer may include preceding lines when asking for highlight offsets.
        let base = bytes[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        let Ok(line) = std::str::from_utf8(&bytes[base..]) else {
            return Ok(None);
        };
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(fuzzy) = &self.plan.fuzzy {
            let hit = fuzzy.borrow_mut().find(line, self.declaration.as_ref());
            return Ok(hit
                .filter(|h| base + h.start >= at)
                .map(|h| Match::new(base + h.start, base + h.end)));
        }
        let Some(file) = &self.declaration else {
            return Ok(None);
        };
        if line.len() > 256 || at - base > line.len() || line.as_bytes().contains(&0) {
            return Ok(None);
        }
        let mut found = None;
        self.regex.find_iter_at(line.as_bytes(), at - base, |hit| {
            if file.is_definition_match(line, &[(hit.start() as u32, hit.end() as u32)]) {
                found = Some(hit.offset(base));
                false
            } else {
                true
            }
        })?;
        Ok(found)
    }
}
