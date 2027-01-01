//! What a user-supplied cargo or cargo-mutants argument list already selects, so that a
//! default selection can stand aside for it.

/// A flag that selects something: its long names and its short letter, if any.
struct Flag {
    long: &'static [&'static str],
    short: Option<char>,
}

impl Flag {
    /// `--long`, `--long=value`, `-s` or `-svalue`.
    fn is_in(&self, arg: &str) -> bool {
        let long = self
            .long
            .iter()
            .any(|name| arg == *name || arg.strip_prefix(name).is_some_and(|r| r.starts_with('=')));
        let short = self.short.is_some_and(|letter| {
            arg.strip_prefix('-')
                .is_some_and(|r| !r.starts_with('-') && r.starts_with(letter))
        });
        long || short
    }

    fn is_in_any(&self, args: &[String]) -> bool {
        args.iter().any(|arg| self.is_in(arg))
    }
}

const PACKAGES: Flag = Flag {
    long: &["--package", "--workspace"],
    short: Some('p'),
};
const FEATURES: Flag = Flag {
    long: &["--features", "--all-features", "--no-default-features"],
    short: None,
};
const FILES: Flag = Flag {
    long: &["--file"],
    short: Some('f'),
};

/// The selections `args` makes itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Selected {
    pub packages: bool,
    pub features: bool,
    pub files: bool,
}

impl Selected {
    pub fn in_args(args: &[String]) -> Self {
        Self {
            packages: PACKAGES.is_in_any(args),
            features: FEATURES.is_in_any(args),
            files: FILES.is_in_any(args),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(args: &[&str]) -> Selected {
        Selected::in_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn long_and_short_forms_select() {
        assert!(selected(&["-p", "a"]).packages);
        assert!(selected(&["-pa"]).packages);
        assert!(selected(&["--package=a"]).packages);
        assert!(selected(&["--workspace"]).packages);
        assert!(selected(&["-f", "x.rs"]).files);
        assert!(selected(&["--file=x.rs"]).files);
        assert!(selected(&["--all-features"]).features);
        assert!(selected(&["--features", "f"]).features);
    }

    #[test]
    fn lookalikes_do_not_select() {
        let none = Selected {
            packages: false,
            features: false,
            files: false,
        };
        assert_eq!(selected(&[]), none);
        assert_eq!(
            selected(&["--packages", "--features-x", "--file-list", "--pa"]),
            none
        );
    }
}
