use crate::{Pass, Plan};

#[warn(clippy::all)]
impl HiArgs {
    pub(crate) fn validate_fff(&self) -> anyhow::Result<()> {
        if self.fff.pass == Pass::Exact && !self.fff.definitions {
            return Ok(());
        }
        anyhow::ensure!(
            matches!(self.mode, Mode::Search(_))
                && self.engine == EngineChoice::Default
                && !self.multiline
                && !self.null_data
                && !self.invert_match
                && self.replace.is_none()
                && self.pre.is_none()
                && !self.search_zip
                && !self.paths.paths.iter().any(|path| path == Path::new("-")),
            "FFF match options require a line-based Rust regex search of files without inversion, replacement, or preprocessing"
        );
        if self.fff.pass == Pass::ExactWithFallback {
            anyhow::ensure!(
                self.patterns.patterns.len() == 1
                    && (3..=64).contains(&self.patterns.patterns[0].len())
                    && self.patterns.patterns[0]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && self.boundary.is_none(),
                "--fff-fuzzy-fallback requires one ASCII identifier of 3 to 64 bytes without -w or -x"
            );
            anyhow::ensure!(
                !self.reports_misses()
                    && self.paths.paths.iter().all(|p| p.is_file() || p.is_dir()),
                "--fff-fuzzy-fallback requires regular files or directories and a mode that prints nothing on a miss"
            );
        }
        Ok(())
    }

    pub(crate) fn start_fuzzy_retry(&mut self) -> bool {
        if self.fff.pass != Pass::ExactWithFallback || !self.matches_possible() {
            return false;
        }
        self.fff.pass = Pass::Fuzzy;
        true
    }

    fn fff_plan(&self) -> Plan {
        let mut plan = Plan {
            definitions: self.fff.definitions,
            ..Plan::default()
        };
        if self.fff.pass == Pass::Fuzzy {
            let pattern = &self.patterns.patterns[0];
            let insensitive = self.case == CaseMode::Insensitive
                || (self.case == CaseMode::Smart
                    && !pattern.bytes().any(|b| b.is_ascii_uppercase()));
            plan.fuzzy = Some(Box::new(std::cell::RefCell::new(
                fff_search::FuzzyLineMatcher::new(pattern, insensitive),
            )));
            return plan;
        }
        if self.fff.no_index || !*crate::FFF_ENABLED {
            return plan;
        }
        #[cfg(unix)]
        if let Some(filter) = self.fff_filter() {
            log::debug!("using a live FFF index");
            plan.filter = Some(std::sync::Arc::new(filter));
        }
        plan
    }

    fn reports_misses(&self) -> bool {
        self.stats.is_some()
            || self.include_zero
            || self.invert_match
            || matches!(self.context, ContextMode::Passthru)
            || matches!(
                self.mode,
                Mode::Search(SearchMode::FilesWithoutMatch | SearchMode::JSON)
            )
    }

    #[cfg(unix)]
    fn fff_filter(&self) -> Option<fff_search::rg::Filter> {
        if self.paths.is_one_file
            || self.reports_misses()
            || self.pre.is_some()
            || self.search_zip
            || self.engine != EngineChoice::Default
            || matches!(self.encoding, EncodingMode::Some(_))
        {
            return None;
        }
        let [root] = self.paths.paths.as_slice() else {
            return None;
        };
        let [pattern] = self.patterns.patterns.as_slice() else {
            return None;
        };
        let folds = self.case != CaseMode::Sensitive;
        let hir;
        let literal = if self.fixed_strings || !fff_search::has_regex_metacharacters(pattern) {
            ascii_literal(pattern.as_bytes(), folds && !self.no_unicode)
        } else {
            if pattern.len() > 8192 {
                return None;
            }
            hir = regex_syntax::ParserBuilder::new()
                .unicode(!self.no_unicode)
                .utf8(false)
                .build()
                .parse(pattern)
                .ok()?;
            required_literal(&hir, folds)
        };
        fff_search::rg::Filter::connect(root, literal)
    }
}

#[cfg(unix)]
fn required_literal(hir: &regex_syntax::hir::Hir, folds: bool) -> &[u8] {
    use regex_syntax::hir::HirKind;
    match hir.kind() {
        HirKind::Literal(lit) => ascii_literal(&lit.0, folds),
        HirKind::Capture(cap) => required_literal(&cap.sub, folds),
        HirKind::Repetition(rep) if rep.min > 0 => required_literal(&rep.sub, folds),
        HirKind::Concat(parts) => parts
            .iter()
            .map(|part| required_literal(part, folds))
            .max_by_key(|s| s.len())
            .unwrap_or_default(),
        _ => &[],
    }
}

#[cfg(unix)]
fn ascii_literal(bytes: &[u8], folds: bool) -> &[u8] {
    // Unicode folds K and S to non-ASCII equivalents absent from the byte index.
    bytes
        .split(|b| !(32..=126).contains(b) || (folds && matches!(b, b'k' | b'K' | b's' | b'S')))
        .max_by_key(|s| s.len())
        .unwrap_or_default()
}
