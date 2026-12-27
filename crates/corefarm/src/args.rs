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

/// Why an invocation can't be compiled remotely, for logs and the summary.
#[derive(Debug, PartialEq, Eq)]
pub enum Skip {
    /// Not a compile to an object file at all (linking, `-E`, `--version`):
    /// nothing to report.
    NotCompile,
    /// A compile corefarm can't split into preprocessing and compiling.
    Why(String),
}

/// Options that make an invocation unsuitable for remote compilation, and why.
fn local_only_reason(a: &str) -> Option<String> {
    let why = if let Some(file) = a.strip_prefix('@') {
        format!("response file {file} could not be read")
    } else if matches!(a, "-E" | "-S" | "-M" | "-MM" | "-P" | "-C" | "-CC" | "-fsyntax-only") {
        format!("{a} is not supported in compile mode")
    } else if a == "-" {
        "source from stdin".into()
    } else if a.starts_with("-x") {
        format!("language override {a}")
    } else if a.starts_with("-save-temps") {
        format!("{a} is not supported in compile mode")
    } else if a.starts_with("-m") && a.ends_with("=native") {
        format!("{a} depends on the build machine")
    } else {
        return None;
    };
    Some(why)
}

fn lang_of(source: &str, compiler: &str) -> Result<Lang, String> {
    let unsupported = || format!("{source}: only C and C++ sources compile remotely");
    let ext = Path::new(source).extension().and_then(std::ffi::OsStr::to_str).ok_or_else(unsupported)?;
    let lang = match ext {
        "c" => Lang::C,
        "cc" | "cp" | "cxx" | "cpp" | "CPP" | "c++" | "C" => Lang::Cxx,
        _ => return Err(unsupported()),
    };
    // g++ / clang++ compile .c files as C++.
    let driver = Path::new(compiler).file_name().and_then(std::ffi::OsStr::to_str).unwrap_or(compiler);
    if lang == Lang::C && driver.contains("++") { Ok(Lang::Cxx) } else { Ok(lang) }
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

    /// Takes one argument (and its value from `it`, if it has one). `Err`
    /// says why the invocation can't be distributed.
    fn take<'a>(&mut self, a: &str, it: &mut impl Iterator<Item = &'a String>, compiler: &str) -> Result<(), String> {
        if let Some(why) = local_only_reason(a) {
            return Err(why);
        }
        let mut value = || it.next().ok_or_else(|| format!("{a} needs a value"));
        if a == "-c" {
            self.has_c = true;
        } else if a == "-o" {
            self.output = Some(value()?.clone());
        } else if a == "--specs" || a == "-specs" {
            // GCC also takes `--specs FILE`; pass it on in one argument.
            let v = value()?;
            self.option(&format!("-specs={v}"));
        } else if let Some(o) = a.strip_prefix("-o") {
            self.output = Some(o.to_owned());
        } else if PRE_FLAGS.contains(&a) {
            self.deps |= a == "-MD" || a == "-MMD";
            self.pre.push(a.to_owned());
        } else if PRE_WITH_VALUE.contains(&a) {
            self.note_dep_opt(a);
            self.pre.push(a.to_owned());
            self.pre.push(value()?.clone());
        } else if PRE_JOINED.iter().any(|p| a.len() > p.len() && a.starts_with(p)) {
            self.note_dep_opt(a);
            self.pre.push(a.to_owned());
        } else if OTHER_WITH_VALUE.contains(&a) {
            let v = value()?;
            self.option_with_value(a, v);
        } else if a.starts_with('-') {
            self.option(a);
        } else {
            self.input(a, compiler)?;
        }
        Ok(())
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
    fn input(&mut self, a: &str, compiler: &str) -> Result<(), String> {
        if self.source.is_some() {
            return Err("several source files in one command".into());
        }
        self.source = Some((a.to_owned(), lang_of(a, compiler)?));
        Ok(())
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
    analyze_why(compiler, args).ok()
}

/// `analyze`, saying why not. Response files must be expanded already
/// (`rsp::expand`); one left over could not be read.
pub fn analyze_why(compiler: &str, args: &[String]) -> Result<Plan, Skip> {
    let is_compile = args.iter().any(|a| a == "-c");
    let why = |w: String| if is_compile { Skip::Why(w) } else { Skip::NotCompile };
    let mut scan = Scan::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        scan.take(arg, &mut it, compiler).map_err(why)?;
    }
    if !scan.has_c {
        return Err(Skip::NotCompile);
    }
    let (source, lang) = scan.source.take().ok_or_else(|| why("no source file".into()))?;
    let output = scan.output.take().unwrap_or_else(|| default_object(&source));
    scan.spell_out_deps(&output);
    scan.pre.push("-E".into());
    scan.pre.push(source.clone());
    Ok(Plan {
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

/// Short description of a job for logs: its source file if one is named
/// (also inside `@response` files), else the first input-like argument.
pub fn label(program: &str, args: &[String]) -> String {
    let name = corefarm_proto::compiler_basename(program);
    let args = expand_response_files(args);
    let mut first = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-o" || OTHER_WITH_VALUE.contains(&a.as_str()) || PRE_WITH_VALUE.contains(&a.as_str()) {
            it.next();
        } else if is_source_name(a) {
            return format!("{name} {}", shorten(a));
        } else if !a.starts_with('-') && first.is_none() {
            first = Some(a);
        }
    }
    match first {
        Some(a) => format!("{name} {}", shorten(a)),
        None => name.to_owned(),
    }
}

/// Keeps logs readable for `sh -c '<long script>'`.
fn shorten(a: &str) -> String {
    let short: String = a.chars().take(48).collect();
    let more = if short.len() < a.len() { "..." } else { "" };
    format!("{short}{more}")
}

fn is_source_name(a: &str) -> bool {
    !a.starts_with('-')
        && Path::new(a).extension().and_then(std::ffi::OsStr::to_str).is_some_and(|e| {
            matches!(e, "c" | "cc" | "cp" | "cxx" | "cpp" | "CPP" | "c++" | "C" | "s" | "S" | "sx" | "m" | "mm")
        })
}

/// Arguments with `@file` replaced by the file's words (whitespace-separated,
/// simple quotes honored), one level deep. Unreadable files stay as they are.
fn expand_response_files(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for a in args {
        match a.strip_prefix('@').and_then(|f| std::fs::read_to_string(f).ok()) {
            Some(text) => out.extend(split_words(&text)),
            None => out.push(a.clone()),
        }
    }
    out
}

fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (_, '\\') => cur.extend(chars.next()),
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            }
            (_, c) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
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
        assert_eq!(label("gcc", &v(&["-MD", "dep", "-c", "x.S"])), "gcc x.S");
    }

    #[test]
    fn label_looks_into_response_files() {
        let rsp = std::env::temp_dir().join(format!("corefarm-label-{}.rsp", std::process::id()));
        std::fs::write(&rsp, "-I\"inc dir\" -DX=1\n-c 'src/my file.c' -o out.o\n").unwrap();
        let arg = format!("@{}", rsp.display());
        assert_eq!(label("/sdk/bin/arm-none-eabi-gcc", &v(&[&arg])), "arm-none-eabi-gcc src/my file.c");
        let _ = std::fs::remove_file(&rsp);
        assert_eq!(label("gcc", &v(&["@/nonexistent.rsp"])), "gcc @/nonexistent.rsp");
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

    #[test]
    fn reasons_for_compiles_only() {
        let why = |args: &[&str]| match analyze_why("gcc", &v(args)) {
            Err(Skip::Why(w)) => w,
            other => panic!("{args:?}: {other:?}"),
        };
        assert_eq!(why(&["-c", "@build/a.rsp"]), "response file build/a.rsp could not be read");
        assert_eq!(why(&["-c", "a.c", "b.c"]), "several source files in one command");
        assert_eq!(why(&["-c", "start.S"]), "start.S: only C and C++ sources compile remotely");
        assert_eq!(why(&["-c", "a.c", "-o"]), "-o needs a value");
        assert_eq!(why(&["-march=native", "-c", "a.c"]), "-march=native depends on the build machine");
        assert_eq!(analyze_why("gcc", &v(&["a.o", "-o", "app"])), Err(Skip::NotCompile));
        assert_eq!(analyze_why("gcc", &v(&["-E", "a.c"])), Err(Skip::NotCompile));
    }

    #[test]
    fn specs_options_reach_both_steps() {
        let p =
            analyze("arm-none-eabi-gcc", &v(&["--specs=nano.specs", "--specs", "nosys.specs", "-c", "a.c"])).unwrap();
        assert_eq!(p.remote_args, v(&["--specs=nano.specs", "-specs=nosys.specs"]));
        assert_eq!(p.preprocess_args, v(&["--specs=nano.specs", "-specs=nosys.specs", "-E", "a.c"]));
    }
}
