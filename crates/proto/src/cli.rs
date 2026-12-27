//! Small helpers for the command lines of all corefarm programs.

use anyhow::{Result, bail};

/// Whether an argument asks for help.
pub fn is_help(arg: &str) -> bool {
    matches!(arg, "-h" | "--help")
}

/// Checks a positional argument (a directory, a file, a name). Something
/// that looks like an option is refused, so `cmd --help` or a misplaced flag
/// never ends up as a file name, e.g. a directory literally called `--help`.
pub fn positional<'a>(what: &str, arg: Option<&'a str>) -> Result<&'a str> {
    match arg {
        None => bail!("missing {what}"),
        Some(a) if a.starts_with('-') && a.len() > 1 => bail!("expected {what}, got option {a}"),
        Some("") => bail!("{what} must not be empty"),
        Some(a) => Ok(a),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positional_arguments() {
        assert_eq!(positional("DIR", Some("certs")).unwrap(), "certs");
        assert_eq!(positional("DIR", Some("-")).unwrap(), "-");
        assert!(positional("DIR", Some("--help")).is_err());
        assert!(positional("DIR", Some("-x")).is_err());
        assert!(positional("DIR", Some("")).is_err());
        assert!(positional("DIR", None).is_err());
        assert!(is_help("--help"));
        assert!(!is_help("--helpme"));
    }
}
