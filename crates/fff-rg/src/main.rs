use fff_search::FuzzyLineMatcher;
use std::cell::RefCell;
use std::process::ExitCode;
use upstream::{flags, haystack, logger, messages, search};

include!(concat!(env!("OUT_DIR"), "/entry.rs"));

mod matcher;
#[cfg(unix)]
mod serve;

fn main() -> ExitCode {
    let first = std::env::args_os().nth(1);
    if first.as_deref().is_some_and(|a| a == "--fff-help") {
        use std::io::Write;
        let help = concat!(
            "fff-rg ",
            env!("CARGO_PKG_VERSION"),
            " (ripgrep ",
            env!("RG_VERSION"),
            ")

fff-rg [OPTIONS] PATTERN [PATH ...]

--help                Show ripgrep options
--fff-no-index        Search on demand without contacting a picker
--fff-definitions     Print matches on source declarations
--fff-fuzzy-fallback  Retry one ASCII identifier of 3 to 64 bytes on an exact miss
--fff-serve [DIR]     Keep an index available in the foreground on Unix

To share an existing picker's content index, start its host with FFF_RG_SHARE=1.
"
        );
        let _ = std::io::stdout().write_all(help.as_bytes());
        return ExitCode::SUCCESS;
    }
    if first.as_deref().is_some_and(|a| a == "--fff-serve") {
        #[cfg(unix)]
        match serve::run() {
            Ok(()) => return ExitCode::SUCCESS,
            Err(err) => eprintln!("fff-rg: {err}"),
        }
        #[cfg(not(unix))]
        eprintln!("fff-rg: index sharing requires Unix");
        return ExitCode::from(2);
    }
    upstream::main()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Pass {
    #[default]
    Exact,
    ExactWithFallback,
    Fuzzy,
}

#[derive(Debug, Default, Clone, Copy)]
struct Options {
    pass: Pass,
    definitions: bool,
    no_index: bool,
}

impl Options {
    fn flag(&mut self, name: &str) -> bool {
        match name {
            "fff-no-index" => self.no_index = true,
            "fff-definitions" => self.definitions = true,
            "fff-fuzzy-fallback" => self.pass = Pass::ExactWithFallback,
            _ => return false,
        }
        true
    }
}

#[derive(Debug, Default, Clone)]
struct Plan {
    definitions: bool,
    fuzzy: Option<Box<RefCell<FuzzyLineMatcher>>>,
    #[cfg(unix)]
    filter: Option<std::sync::Arc<fff_search::rg::Filter>>,
}

impl Plan {
    fn excludes(
        &self,
        #[cfg_attr(not(unix), allow(unused_variables))] hay: &haystack::Haystack,
    ) -> bool {
        #[cfg(unix)]
        if let Some(filter) = &self.filter
            && !hay.is_explicit()
            && let Some(ino) = hay.dent.ino()
            && filter.excludes(ino, hay.path())
        {
            log::trace!("FFF index skipped {}", hay.path().display());
            return true;
        }
        false
    }
}
