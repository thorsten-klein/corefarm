//! Classifies a gcc/clang command line and splits it into a local
//! preprocessing step and a remote compile step.

use std::path::Path;

use corefarm_proto::Lang;

/// How to distribute one compiler invocation.
#[derive(Debug, PartialEq)]
pub struct Plan {
    pub lang: Lang,
    pub source: String,
    pub output: String,
    /// Arguments for the local `compiler -E` run (preprocessed source goes to stdout).
    pub preprocess_args: Vec<String>,
    /// Arguments for the remote compile; the helper adds `-x`, input, `-c` and `-o`.
    pub remote_args: Vec<String>,
    /// `--target=X` / `-target X` flags, needed to ask the compiler for its triple.
    pub target_args: Vec<String>,
}

/// Preprocessor options that take a separate value argument.
const PRE_WITH_VALUE: &[&str] = &[
    "-I",
    "-D",
    "-U",
    "-include",
    "-imacros",
    "-isystem",
    "-iquote",
    "-idirafter",
    "-iprefix",
    "-iwithprefix",
    "-iwithprefixbefore",
    "-isysroot",
    "-Xpreprocessor",
    "-MF",
    "-MT",
    "-MQ",
];

/// Preprocessor options that may carry their value joined, e.g. `-Iinclude`.
const PRE_JOINED: &[&str] = &[
    "-I",
    "-D",
    "-U",
    "-MF",
    "-MT",
    "-MQ",
    "-isystem",
    "-iquote",
    "-idirafter",
    "-include",
    "-imacros",
    "-isysroot",
    "-Wp,",
];

/// Preprocessor options without a value.
const PRE_FLAGS: &[&str] = &["-MD", "-MMD", "-MP", "-MG", "-nostdinc", "-nostdinc++", "-undef", "-H"];

/// Non-preprocessor options that take a separate value argument.
const OTHER_WITH_VALUE: &[&str] =
    &["-Xassembler", "-Xlinker", "-Xclang", "-L", "-l", "--param", "-target", "-aux-info", "-T", "-u", "-z", "-e"];

/// Options that make an invocation unsuitable for remote compilation.
fn is_local_only(a: &str) -> bool {
    matches!(a, "-E" | "-S" | "-M" | "-MM" | "-" | "-P" | "-C" | "-CC" | "-fsyntax-only")
        || a.starts_with("-x")
        || a.starts_with("-save-temps")
        || a.starts_with('@')
        || (a.starts_with("-m") && a.ends_with("=native"))
}

fn lang_of(source: &str, compiler: &str) -> Option<Lang> {
    let ext = Path::new(source).extension()?.to_str()?;
    let lang = match ext {
        "c" => Lang::C,
        "cc" | "cp" | "cxx" | "cpp" | "CPP" | "c++" | "C" => Lang::Cxx,
        _ => return None,
    };
    // g++ / clang++ compile .c files as C++.
    let driver = Path::new(compiler).file_name().and_then(std::ffi::OsStr::to_str).unwrap_or(compiler);
    if lang == Lang::C && driver.contains("++") { Some(Lang::Cxx) } else { Some(lang) }
}

fn default_object(source: &str) -> String {
    let stem = Path::new(source).file_stem().and_then(std::ffi::OsStr::to_str).unwrap_or("a");
    format!("{stem}.o")
}

/// What `analyze` collects while walking the arguments.
#[derive(Default)]
struct Scan {
    pre: Vec<String>,
    remote: Vec<String>,
    target_args: Vec<String>,
    has_c: bool,
    source: Option<(String, Lang)>,
    output: Option<String>,
    deps: bool,
    dep_file: bool,
    dep_target: bool,
}

impl Scan {
    fn note_dep_opt(&mut self, a: &str) {
        if a.starts_with("-MF") {
            self.dep_file = true;
        }
        if a.starts_with("-MT") || a.starts_with("-MQ") {
            self.dep_target = true;
        }
    }

    /// Takes one argument (and its value from `it`, if it has one). `None`
    /// means the invocation can't be distributed.
    fn take<'a>(&mut self, a: &str, it: &mut impl Iterator<Item = &'a String>, compiler: &str) -> Option<()> {
        if is_local_only(a) {
            return None;
        }
        if a == "-c" {
            self.has_c = true;
        } else if a == "-o" {
            self.output = Some(it.next()?.clone());
        } else if let Some(o) = a.strip_prefix("-o") {
            self.output = Some(o.to_owned());
        } else if PRE_FLAGS.contains(&a) {
            self.deps |= a == "-MD" || a == "-MMD";
            self.pre.push(a.to_owned());
        } else if PRE_WITH_VALUE.contains(&a) {
            self.note_dep_opt(a);
            self.pre.push(a.to_owned());
            self.pre.push(it.next()?.clone());
        } else if PRE_JOINED.iter().any(|p| a.len() > p.len() && a.starts_with(p)) {
            self.note_dep_opt(a);
            self.pre.push(a.to_owned());
        } else if OTHER_WITH_VALUE.contains(&a) {
            self.option_with_value(a, it.next()?);
        } else if a.starts_with('-') {
            self.option(a);
        } else {
            self.input(a, compiler)?;
        }
        Some(())
    }

    /// An option with a separate value that both steps need.
    fn option_with_value(&mut self, a: &str, v: &str) {
        if a == "-target" {
            self.target_args.extend([a.to_owned(), v.to_owned()]);
        }
        for dst in [&mut self.pre, &mut self.remote] {
            dst.push(a.to_owned());
            dst.push(v.to_owned());
        }
    }

    /// Any other option: both steps get it.
    fn option(&mut self, a: &str) {
        if a.starts_with("--target=") {
            self.target_args.push(a.to_owned());
        }
        self.pre.push(a.to_owned());
        self.remote.push(a.to_owned());
    }

    /// A source file; a second one makes the invocation local.
    fn input(&mut self, a: &str, compiler: &str) -> Option<()> {
        if self.source.is_some() {
            return None;
        }
        self.source = Some((a.to_owned(), lang_of(a, compiler)?));
        Some(())
    }

    /// `-MD`/`-MMD` derive the dep file and target from `-o`, which the
    /// preprocessing run doesn't get, so spell them out.
    fn spell_out_deps(&mut self, output: &str) {
        if !self.deps {
            return;
        }
        if !self.dep_file {
            self.pre.push("-MF".into());
            self.pre.push(Path::new(output).with_extension("d").to_string_lossy().into_owned());
        }
        if !self.dep_target {
            self.pre.push("-MQ".into());
            self.pre.push(output.to_owned());
        }
    }
}

/// Returns `None` when the invocation is not a single-source `-c` compile that
/// can be distributed (linking, `-E`, response files, unknown sources, ...).
pub fn analyze(compiler: &str, args: &[String]) -> Option<Plan> {
    let mut scan = Scan::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        scan.take(arg, &mut it, compiler)?;
    }
    if !scan.has_c {
        return None;
    }
    let (source, lang) = scan.source.take()?;
    let output = scan.output.take().unwrap_or_else(|| default_object(&source));
    scan.spell_out_deps(&output);
    scan.pre.push("-E".into());
    scan.pre.push(source.clone());
    Some(Plan {
        lang,
        source,
        output,
        preprocess_args: scan.pre,
        remote_args: scan.remote,
        target_args: scan.target_args,
    })
}

/// Whether a compiler invocation may run in the remote sandbox (`Exec` mode).
/// Any compile step qualifies, including ones `analyze` rejects (several
/// sources, `-S`, response files, `-x`), since the sandbox sees every file.
/// Linking stays local: it reads many large inputs and is cheap on CPU.
pub fn exec_eligible(args: &[String]) -> bool {
    let compiles = args.iter().any(|a| a == "-c" || a == "-S");
    let host_specific = args.iter().any(|a| a == "-" || (a.starts_with("-m") && a.ends_with("=native")));
    compiles && !host_specific
}

/// Short description of a job for logs: the first input-like argument.
pub fn label(program: &str, args: &[String]) -> String {
    let name = corefarm_proto::compiler_basename(program);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-o" || OTHER_WITH_VALUE.contains(&a.as_str()) || PRE_WITH_VALUE.contains(&a.as_str()) {
            it.next();
        } else if !a.starts_with('-') {
            // Keep logs readable for `sh -c '<long script>'`.
            let short: String = a.chars().take(48).collect();
            let more = if short.len() < a.len() { "..." } else { "" };
            return format!("{name} {short}{more}");
        }
    }
    name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn splits_preprocessor_and_compile_flags() {
        let p = analyze("gcc", &v(&["-O2", "-Iinc", "-I", "inc2", "-DX=1", "-c", "a.c", "-o", "b/a.o"])).unwrap();
        assert_eq!(p.lang, Lang::C);
        assert_eq!(p.source, "a.c");
        assert_eq!(p.output, "b/a.o");
        assert_eq!(p.preprocess_args, v(&["-O2", "-Iinc", "-I", "inc2", "-DX=1", "-E", "a.c"]));
        assert_eq!(p.remote_args, v(&["-O2"]));
    }

    #[test]
    fn dep_file_and_target_spelled_out() {
        let p = analyze("gcc", &v(&["-MMD", "-MP", "-c", "src/x.c", "-o", "build/x.o"])).unwrap();
        assert_eq!(p.preprocess_args, v(&["-MMD", "-MP", "-MF", "build/x.d", "-MQ", "build/x.o", "-E", "src/x.c"]));
        assert!(p.remote_args.is_empty());
    }

    #[test]
    fn explicit_dep_file_kept() {
        let p = analyze("gcc", &v(&["-MD", "-MFdeps/x.d", "-MT", "t", "-c", "x.c"])).unwrap();
        assert_eq!(p.preprocess_args, v(&["-MD", "-MFdeps/x.d", "-MT", "t", "-E", "x.c"]));
    }

    #[test]
    fn default_output_and_joined_o() {
        assert_eq!(analyze("cc", &v(&["-c", "dir/foo.c"])).unwrap().output, "foo.o");
        assert_eq!(analyze("cc", &v(&["-c", "foo.c", "-oout.o"])).unwrap().output, "out.o");
    }

    #[test]
    fn cxx_detection() {
        assert_eq!(analyze("g++", &v(&["-c", "a.c"])).unwrap().lang, Lang::Cxx);
        assert_eq!(analyze("/usr/bin/clang++-17", &v(&["-c", "a.c"])).unwrap().lang, Lang::Cxx);
        assert_eq!(analyze("gcc", &v(&["-c", "a.cpp"])).unwrap().lang, Lang::Cxx);
    }

    #[test]
    fn value_flags_shared_by_both_steps() {
        let p = analyze("clang", &v(&["-target", "x86_64-linux-gnu", "-c", "a.c"])).unwrap();
        assert_eq!(p.remote_args, v(&["-target", "x86_64-linux-gnu"]));
        assert_eq!(p.target_args, v(&["-target", "x86_64-linux-gnu"]));
        let p = analyze("clang", &v(&["--target=aarch64-linux-gnu", "-O2", "-c", "a.c"])).unwrap();
        assert_eq!(p.target_args, v(&["--target=aarch64-linux-gnu"]));
    }

    #[test]
    fn exec_eligibility() {
        assert!(exec_eligible(&v(&["-c", "a.c", "b.c"])));
        assert!(exec_eligible(&v(&["-S", "a.c"])));
        assert!(exec_eligible(&v(&["-c", "@rsp"])));
        assert!(!exec_eligible(&v(&["a.o", "-o", "app"])), "linking stays local");
        assert!(!exec_eligible(&v(&["-c", "-"])), "stdin is not forwarded");
        assert!(!exec_eligible(&v(&["-march=native", "-c", "a.c"])));
    }

    #[test]
    fn labels() {
        assert_eq!(label("/usr/bin/gcc", &v(&["-I", "inc", "-o", "x.o", "-c", "src/a.c"])), "gcc src/a.c");
        assert_eq!(label("protoc", &v(&["--cpp_out=.", "msg.proto"])), "protoc msg.proto");
        assert_eq!(label("gcc", &v(&["--version"])), "gcc");
    }

    #[test]
    fn not_distributable() {
        for args in [
            &["a.c", "-o", "a"][..],         // link
            &["-E", "a.c"],                  // preprocess only
            &["-S", "a.c"],                  // assembly output
            &["-c", "a.c", "b.c"],           // multiple sources
            &["-c", "a.s"],                  // not C/C++
            &["-c", "-x", "c", "a.txt"],     // language override
            &["-c", "@rsp"],                 // response file
            &["-march=native", "-c", "a.c"], // host-dependent
            &["-M", "a.c"],                  // deps only
            &["-c", "a.c", "-o"],            // missing value
        ] {
            assert_eq!(analyze("gcc", &v(args)), None, "{args:?}");
        }
    }
}
