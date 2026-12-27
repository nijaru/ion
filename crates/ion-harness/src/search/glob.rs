use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

pub(crate) struct Glob {
    matcher: GlobSet,
    basename: bool,
}

impl Glob {
    pub(crate) fn find(pattern: &str) -> Result<Self, globset::Error> {
        let pattern = pattern.trim_start_matches("./");
        let ignore_case = !pattern.chars().any(char::is_uppercase);
        Self::build(pattern, !pattern.contains('/'), ignore_case)
    }

    pub(crate) fn relative(pattern: &str) -> Result<Self, globset::Error> {
        // A leading slash anchors even a single filename to the grep root.
        let basename = !pattern.contains('/');
        Self::build(
            pattern.strip_prefix('/').unwrap_or(pattern),
            basename,
            false,
        )
    }

    fn build(pattern: &str, basename: bool, ignore_case: bool) -> Result<Self, globset::Error> {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(true)
            .case_insensitive(ignore_case)
            .build()?;
        // Unlike compile_matcher(), set construction reports regex compilation errors.
        let matcher = GlobSetBuilder::new().add(glob).build()?;
        Ok(Self { matcher, basename })
    }

    pub(crate) fn matches(&self, rel: &str) -> bool {
        let name = if self.basename {
            rel.rsplit('/').next().unwrap_or(rel)
        } else {
            rel
        };
        self.matcher.is_match(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_uses_smart_case_and_preserves_absolute_roots() {
        for (pattern, path, expected) in [
            ("././main.rs", "src/Main.RS", true),
            ("Main.rs", "src/main.rs", false),
            ("*.RS", "src/Main.RS", true),
            ("[A-Z]*.rs", "src/main.rs", false),
            ("./src/*.rs", "Src/Main.rs", true),
            ("src/*.rs", "pkg/src/main.rs", false),
            ("/tmp/project/*.rs", "/tmp/project/main.rs", true),
            ("/tmp/project/*.rs", "tmp/project/main.rs", false),
            ("!foo", "dir/!foo", true),
        ] {
            assert_eq!(
                Glob::find(pattern).unwrap().matches(path),
                expected,
                "{pattern:?} {path:?}"
            );
        }
    }

    #[test]
    fn grep_anchors_and_globset_syntax() {
        for (pattern, path, expected) in [
            ("*.rs", "src/lib.rs", true),
            ("*.rs", "src/lib.RS", false),
            ("/*.rs", "lib.rs", true),
            ("/*.rs", "src/lib.rs", false),
            ("/src/*.rs", "src/lib.rs", true),
            ("src/*.rs", "src/nested/lib.rs", false),
            ("src/?a", "src//a", false),
            ("src/?.rs", "src/a.rs", true),
            ("**/src/*.rs", "src/lib.rs", true),
            ("**/src/*.rs", "pkg/src/lib.rs", true),
            ("src/**/lib.rs", "src/lib.rs", true),
            ("src/**/lib.rs", "src/a/b/lib.rs", true),
            ("src/**", "src", false),
            ("src/**", "src/a/b", true),
            // Only a complete ** component spans directories.
            ("src/a**b", "src/a/x/b", false),
            ("src/a**b", "src/axb", true),
            ("src/***/b", "src/a/x/b", false),
            ("[a-c][!0-9]", "dir/bx", true),
            ("[a-c][!0-9]", "dir/b2", false),
            ("*.{rs,txt}", "dir/file.txt", true),
            // globset ignores empty alternatives by default.
            ("lib{,64}", "lib", false),
            ("lib{,64}", "lib64", true),
            (r"literal\*\?", "dir/literal*?", true),
            (r"\[abc", "[abc", true),
            ("*.env", ".env", true),
            ("*.txt", "two\nlines.txt", true),
            // globset matches bytes, not Unicode scalar values.
            ("?", "é", false),
            ("??", "é", true),
        ] {
            assert_eq!(
                Glob::relative(pattern).unwrap().matches(path),
                expected,
                "{pattern:?} {path:?}"
            );
        }
    }

    #[test]
    fn malformed_patterns_are_errors_not_literal_fallbacks() {
        for pattern in ["[abc", "[z-a]", "{foo,bar", "foo}", "trailing\\"] {
            assert!(Glob::find(pattern).is_err(), "{pattern:?}");
            assert!(Glob::relative(pattern).is_err(), "{pattern:?}");
        }
    }
}
