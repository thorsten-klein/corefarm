//! Classifies a `cl.exe` / `clang-cl` command line and splits it into one
//! job per source file: a local preprocessing step, a compile step for a
//! helper, and the equivalent local command.
//!
//! Options start with `/` or `-` and are case-sensitive, like in `cl.exe`.
//! Everything that writes files besides the object, needs files a helper
//! doesn't have, or links stays local.

use corefarm_proto::Lang;

/// One source file of an invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub path: String,
    pub lang: Lang,
}

impl Source {
    /// `/Tc<path>` or `/Tp<path>`: names the file and its language at once,
    /// so `/TC`, `/TP` and the file extension no longer matter.
    pub fn spec(&self) -> String {
        match self.lang {
            Lang::C => format!("/Tc{}", self.path),
            Lang::Cxx => format!("/Tp{}", self.path),
        }
    }
}

/// How to distribute the compile of one source file.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub source: Source,
    pub output: String,
    /// Arguments that preprocess the source to stdout (`/E`) with the
    /// original preprocessor options, `/showIncludes` included.
    pub preprocess_args: Vec<String>,
    /// Compile options for the preprocessed source: no preprocessor options,
    /// no input, no `/c` or `/Fo`. The compiler adds those.
    pub remote_args: Vec<String>,
    /// Arguments that compile this source locally, producing the same
    /// object as the remote compile (`/Zi` rewritten to `/Z7`).
    pub local_args: Vec<String>,
    /// `--target=`, `-target`, `-m32`, `-m64`: select the target of `clang-cl`.
    pub target_args: Vec<String>,
    /// `/GL`: the object holds compiler-specific IR; only the very same
    /// `cl.exe` may compile it.
    pub whole_program: bool,
    /// Debug info in the object (`/Z7`, or `/Zi` rewritten), which records
    /// the working directory.
    pub debug: bool,
}

/// Result of analyzing a command line.
#[derive(Debug, PartialEq)]
pub enum Analysis {
    /// Run the original command line locally, for this reason.
    Local(String),
    /// Distributable: one plan per source file.
    Jobs(Vec<Plan>),
}

/// Choices that change what is distributable.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Compile `/Yu` sources without their precompiled header: the header
    /// is preprocessed like any other include.
    pub pch_expand: bool,
    /// Treat `/ZI` (edit and continue) like `/Zi`: compile with `/Z7`.
    /// Edit and continue then no longer works for these objects.
    pub zi_to_z7: bool,
}

/// File system queries, replaceable in tests.
pub trait Fs {
    fn is_dir(&self, path: &str) -> bool;
    fn is_file(&self, path: &str) -> bool;
}

pub struct RealFs;

impl Fs for RealFs {
    fn is_dir(&self, path: &str) -> bool {
        std::path::Path::new(path).is_dir()
    }
    fn is_file(&self, path: &str) -> bool {
        std::path::Path::new(path).is_file()
    }
}

/// Where an option goes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// Preprocessing and the local compile, not the remote compile.
    Pre,
    /// Every step.
    Both,
}

/// Options that keep the whole invocation local, by prefix (after `-` is
/// turned into `/`), with the reason shown in verbose mode.
const LOCAL_PREFIXES: &[(&str, &str)] = &[
    ("/Yc", "creates a precompiled header"),
    ("/clr", "C++/CLI"),
    ("/AI", "C++/CLI"),
    ("/FU", "C++/CLI"),
    ("/ZW", "C++/CX"),
    ("/analyze", "code analysis writes extra files"),
    ("/sourceDependencies", "writes a dependency file"),
    ("/scanDependencies", "writes a dependency file"),
    ("/interface", "C++ modules"),
    ("/internalPartition", "C++ modules"),
    ("/ifc", "C++ modules"),
    ("/headerUnit", "C++ modules"),
    ("/headerName", "C++ modules"),
    ("/exportHeader", "C++ modules"),
    ("/reference", "C++ modules"),
    ("/translateInclude", "C++ modules"),
    ("/fmodule", "C++ modules"),
    ("/FA", "writes an assembly listing"),
    ("/Fa", "writes an assembly listing"),
    ("/FR", "writes browse information"),
    ("/Fr", "writes browse information"),
    ("/Fm", "writes a map file"),
    ("/Fx", "writes merged injected code"),
    ("/Fe", "links"),
    ("/Fi", "preprocesses to a file"),
    ("/doc", "writes XML documentation"),
    ("/clang:", "passes raw clang options"),
    ("/Xclang", "passes raw clang options"),
    ("/B1", "replaces a compiler pass"),
    ("/B2", "replaces a compiler pass"),
    ("/Bx", "replaces a compiler pass"),
    ("/Bk", "replaces a compiler pass"),
    ("/Bl", "replaces a compiler pass"),
    ("/MJ", "writes a compilation database entry"),
    ("/fprofile", "profile files live on this machine"),
    ("/fsanitize-ignorelist", "reads a file on this machine"),
    ("/fsanitize-blacklist", "reads a file on this machine"),
    ("/fcrash-diagnostics", "writes extra files"),
    ("/ftime-trace", "writes extra files"),
    ("/fplugin", "loads a plugin"),
    ("/Xparser", "passes raw compiler options"),
];

/// Options that keep the whole invocation local, exactly.
const LOCAL_EXACT: &[(&str, &str)] = &[
    ("/E", "preprocesses only"),
    ("/P", "preprocesses only"),
    ("/EP", "preprocesses only"),
    ("/Zs", "checks syntax only"),
    ("/ZI", "edit and continue needs the shared PDB"),
    ("/link", "links"),
    ("/-analyze", "code analysis"),
    ("/-precompile", "C++ modules"),
    ("/Gm", "minimal rebuild writes an .idb file"),
    ("/o", "-o instead of /Fo"),
    ("/", "not an option"),
];

/// Preprocessor options taking a value, joined or as the next argument.
const PRE_WITH_VALUE: &[&str] = &["/I", "/D", "/U", "/FI", "/external:I", "/imsvc", "/isystem", "/include"];

/// Preprocessor options taking a joined value or none.
const PRE_PREFIXES: &[&str] = &[
    "/showIncludes",
    "/external:env:",
    "/external:anglebrackets",
    "/winsysroot",
    "/vctoolsdir",
    "/vctoolsversion",
    "/winsdkdir",
    "/winsdkversion",
];

/// Preprocessor options without a value.
const PRE_EXACT: &[&str] = &["/u", "/X", "/C"];

/// Options that only matter for the PDB, the precompiled header or
/// `cl.exe`'s own parallelism. Dropped from every generated command:
/// sources are compiled one by one, with `/Z7`, without a precompiled header.
const DROPPED_PREFIXES: &[&str] = &["/Fd", "/FS", "/MP", "/Fp", "/Zf", "/Yl", "/Y-"];

/// Output options with a joined value, also accepting `/Fo: path`.
fn output_value(a: &str, prefix: &str, it: &mut std::slice::Iter<'_, String>) -> Option<Option<String>> {
    let rest = a.strip_prefix(prefix)?;
    Some(match rest.strip_prefix(':') {
        Some("") => it.next().cloned(),
        Some(v) => Some(v.to_owned()),
        None => Some(rest.to_owned()),
    })
}

/// File extensions `cl.exe` compiles without `/TC` / `/TP`.
fn lang_of(path: &str) -> Option<Lang> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "c" => Some(Lang::C),
        "cpp" | "cxx" | "cc" | "c++" | "cp" => Some(Lang::Cxx),
        _ => None,
    }
}

fn stem(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(s, _)| s)
}

/// The object file `cl.exe` writes for `source` given `/Fo` (if any).
pub fn object_path(fo: Option<&str>, source: &str, fs: &dyn Fs) -> String {
    let obj = format!("{}.obj", stem(source));
    match fo {
        None | Some("") => obj,
        Some(f) if f.ends_with(['/', '\\']) => format!("{f}{obj}"),
        Some(f) if fs.is_dir(f) => {
            let sep = if f.contains('\\') || cfg!(windows) { '\\' } else { '/' };
            format!("{f}{sep}{obj}")
        }
        Some(f) => {
            let name = f.rsplit(['/', '\\']).next().unwrap_or(f);
            if name.contains('.') { f.to_owned() } else { format!("{f}.obj") }
        }
    }
}

/// `/Fo` names a directory (rather than one object file).
fn output_is_dir(fo: Option<&str>, fs: &dyn Fs) -> bool {
    match fo {
        None | Some("") => true,
        Some(f) => f.ends_with(['/', '\\']) || fs.is_dir(f),
    }
}

/// Everything collected from the command line.
#[derive(Default)]
struct Parsed {
    /// Options for the generated commands, in their original order.
    opts: Vec<(Kind, String)>,
    target_args: Vec<String>,
    compile_only: bool,
    output: Option<String>,
    /// Sources and their explicit language (`/Tc`, `/Tp`), if any.
    inputs: Vec<(String, Option<Lang>)>,
    lang_all: Option<Lang>,
    whole_program: bool,
    debug: bool,
    use_pch: bool,
    zi_to_z7: bool,
}

/// What one argument means.
enum Step {
    Opt(Kind, String),
    /// Several arguments' worth, e.g. `/I dir` kept as two.
    Opts(Kind, Vec<String>),
    Drop,
    Local(String),
    Done,
}

impl Parsed {
    /// Handles options that need state; returns `None` for the rest.
    fn special(&mut self, a: &str, norm: &str, it: &mut std::slice::Iter<'_, String>) -> Option<Step> {
        let step = match norm {
            "/c" => {
                self.compile_only = true;
                Step::Drop
            }
            "/TC" => {
                self.lang_all = Some(Lang::C);
                Step::Drop
            }
            "/TP" => {
                self.lang_all = Some(Lang::Cxx);
                Step::Drop
            }
            "/Zi" => {
                // Object-embedded debug info: no PDB shared between compiles
                // (and no mspdbsrv), so any machine can compile the source.
                self.debug = true;
                Step::Opt(Kind::Both, "/Z7".into())
            }
            "/Z7" => {
                self.debug = true;
                Step::Opt(Kind::Both, a.to_owned())
            }
            "/GL" => {
                self.whole_program = true;
                Step::Opt(Kind::Both, a.to_owned())
            }
            "/m32" | "/m64" => {
                self.target_args.push(a.to_owned());
                Step::Opt(Kind::Both, a.to_owned())
            }
            "/target" => {
                let v = it.next()?.clone();
                self.target_args.extend([a.to_owned(), v.clone()]);
                Step::Opts(Kind::Both, vec![a.to_owned(), v])
            }
            _ if norm.starts_with("/Yu") => {
                self.use_pch = true;
                Step::Drop
            }
            _ if norm.starts_with("/Tc") || norm.starts_with("/Tp") => {
                let lang = if norm.starts_with("/Tc") { Lang::C } else { Lang::Cxx };
                let path = match &a[3..] {
                    "" => it.next()?.clone(),
                    p => p.to_owned(),
                };
                self.inputs.push((path, Some(lang)));
                Step::Drop
            }
            _ if norm.starts_with("/Fo") => match output_value(a, &a[..3], it)? {
                Some(out) => {
                    self.output = Some(out);
                    Step::Drop
                }
                None => Step::Local(format!("{a} without a value")),
            },
            _ => return None,
        };
        Some(step)
    }
}

/// Classifies one option (an argument starting with `/` or `-`).
fn classify(p: &mut Parsed, a: &str, it: &mut std::slice::Iter<'_, String>) -> Step {
    if a == "--" {
        p.inputs.extend(it.by_ref().map(|s| (s.clone(), None)));
        return Step::Done;
    }
    if a.starts_with("--target=") {
        p.target_args.push(a.to_owned());
        return Step::Opt(Kind::Both, a.to_owned());
    }
    let norm = format!("/{}", &a[1..]);
    let norm = norm.as_str();
    if norm == "/analyze-" {
        // Emitted by MSBuild whenever code analysis is off.
        return Step::Opt(Kind::Both, a.to_owned());
    }
    if norm == "/ZI" && p.zi_to_z7 {
        p.debug = true;
        return Step::Opt(Kind::Both, "/Z7".into());
    }
    if let Some((_, why)) = LOCAL_EXACT.iter().find(|(o, _)| *o == norm) {
        return Step::Local(format!("{a}: {why}"));
    }
    if let Some((_, why)) = LOCAL_PREFIXES.iter().find(|(o, _)| norm.starts_with(o)) {
        return Step::Local(format!("{a}: {why}"));
    }
    if let Some(step) = p.special(a, norm, it) {
        return step;
    }
    if DROPPED_PREFIXES.iter().any(|o| norm.starts_with(o)) {
        return Step::Drop;
    }
    if let Some(o) = PRE_WITH_VALUE.iter().find(|o| norm.starts_with(**o)) {
        if norm.len() == o.len() {
            return match it.next() {
                Some(v) => Step::Opts(Kind::Pre, vec![a.to_owned(), v.clone()]),
                None => Step::Local(format!("{a} without a value")),
            };
        }
        return Step::Opt(Kind::Pre, a.to_owned());
    }
    if PRE_EXACT.contains(&norm) || PRE_PREFIXES.iter().any(|o| norm.starts_with(o)) {
        return Step::Opt(Kind::Pre, a.to_owned());
    }
    Step::Opt(Kind::Both, a.to_owned())
}

/// Whether an argument starting with `/` is a Unix absolute path rather than
/// an option (clang-cl on Linux and macOS).
fn is_unix_path(a: &str, fs: &dyn Fs) -> bool {
    a.starts_with('/') && a[1..].contains('/') && fs.is_file(a)
}

fn parse(args: &[String], opts: Options, fs: &dyn Fs) -> Result<Parsed, String> {
    let mut p = Parsed { zi_to_z7: opts.zi_to_z7, ..Parsed::default() };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let a = arg.as_str();
        let is_opt = (a.starts_with('/') && !is_unix_path(a, fs)) || (a.starts_with('-') && a.len() > 1);
        if !is_opt {
            if a.starts_with('@') {
                return Err(format!("{a}: unexpanded response file"));
            }
            p.inputs.push((a.to_owned(), None));
            continue;
        }
        match classify(&mut p, a, &mut it) {
            Step::Opt(kind, o) => p.opts.push((kind, o)),
            Step::Opts(kind, os) => p.opts.extend(os.into_iter().map(|o| (kind, o))),
            Step::Drop => {}
            Step::Local(why) => return Err(why),
            Step::Done => break,
        }
    }
    Ok(p)
}

fn sources(p: &Parsed) -> Result<Vec<Source>, String> {
    p.inputs
        .iter()
        .map(|(path, explicit)| {
            let lang = explicit.or(p.lang_all).or_else(|| lang_of(path));
            lang.map(|lang| Source { path: path.clone(), lang }).ok_or_else(|| format!("{path}: not a C or C++ source"))
        })
        .collect()
}

/// Decides whether and how an invocation can be distributed. `args` must
/// have its response files expanded.
pub fn analyze(args: &[String], opts: Options, fs: &dyn Fs) -> Analysis {
    match plans(args, opts, fs) {
        Ok(jobs) => Analysis::Jobs(jobs),
        Err(why) => Analysis::Local(why),
    }
}

fn plans(args: &[String], opts: Options, fs: &dyn Fs) -> Result<Vec<Plan>, String> {
    let p = parse(args, opts, fs)?;
    if !p.compile_only {
        return Err("no /c: links".into());
    }
    if p.use_pch && !opts.pch_expand {
        return Err("/Yu: uses a precompiled header (set COREFARM_MSVC_PCH=expand to distribute)".into());
    }
    let sources = sources(&p)?;
    if sources.is_empty() {
        return Err("no source file".into());
    }
    if sources.len() > 1 && !output_is_dir(p.output.as_deref(), fs) {
        return Err("several sources but /Fo names a file".into());
    }
    let pick = |want: &dyn Fn(Kind) -> bool| -> Vec<String> {
        p.opts.iter().filter(|(k, _)| want(*k)).map(|(_, o)| o.clone()).collect()
    };
    let local_opts = pick(&|_| true);
    let remote_args = pick(&|k| k == Kind::Both);
    Ok(sources
        .into_iter()
        .map(|source| {
            let output = object_path(p.output.as_deref(), &source.path, fs);
            let mut preprocess_args = local_opts.clone();
            preprocess_args.extend(["/E".to_owned(), source.spec()]);
            let mut local_args = local_opts.clone();
            local_args.extend(["/c".to_owned(), format!("/Fo{output}"), source.spec()]);
            Plan {
                source,
                output,
                preprocess_args,
                remote_args: remote_args.clone(),
                local_args,
                target_args: p.target_args.clone(),
                whole_program: p.whole_program,
                debug: p.debug,
            }
        })
        .collect())
}

/// Short description of a job for logs.
pub fn label(driver: &str, plan: &Plan) -> String {
    format!("{} {}", corefarm_proto::compiler_basename(driver), plan.source.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeFs(&'static [&'static str]);

    impl Fs for FakeFs {
        fn is_dir(&self, path: &str) -> bool {
            self.0.contains(&path)
        }
        fn is_file(&self, path: &str) -> bool {
            self.0.contains(&path)
        }
    }

    const NOFS: FakeFs = FakeFs(&[]);

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn jobs(args: &[&str]) -> Vec<Plan> {
        match analyze(&v(args), Options::default(), &NOFS) {
            Analysis::Jobs(j) => j,
            Analysis::Local(why) => panic!("{args:?} stays local: {why}"),
        }
    }

    fn local(args: &[&str]) -> String {
        match analyze(&v(args), Options::default(), &NOFS) {
            Analysis::Local(why) => why,
            Analysis::Jobs(_) => panic!("{args:?} should stay local"),
        }
    }

    #[test]
    fn single_source_split() {
        let j =
            jobs(&["/nologo", "/c", "/O2", "/Iinc", "/I", "inc2", "-DX=1", "/EHsc", "src\\a.cpp", "/Fobuild\\a.obj"]);
        assert_eq!(j.len(), 1);
        let p = &j[0];
        assert_eq!(p.source, Source { path: "src\\a.cpp".into(), lang: Lang::Cxx });
        assert_eq!(p.output, "build\\a.obj");
        assert_eq!(
            p.preprocess_args,
            v(&["/nologo", "/O2", "/Iinc", "/I", "inc2", "-DX=1", "/EHsc", "/E", "/Tpsrc\\a.cpp"])
        );
        assert_eq!(p.remote_args, v(&["/nologo", "/O2", "/EHsc"]));
        assert_eq!(
            p.local_args,
            v(&["/nologo", "/O2", "/Iinc", "/I", "inc2", "-DX=1", "/EHsc", "/c", "/Fobuild\\a.obj", "/Tpsrc\\a.cpp"])
        );
        assert!(!p.debug && !p.whole_program);
    }

    #[test]
    fn zi_becomes_z7_and_pdb_options_go() {
        let p = &jobs(&["/c", "/Zi", "/FS", "/Fdbuild\\vc143.pdb", "/MP8", "a.c"])[0];
        assert_eq!(p.remote_args, v(&["/Z7"]));
        assert_eq!(p.local_args, v(&["/Z7", "/c", "/Foa.obj", "/Tca.c"]));
        assert!(p.debug);
        assert!(jobs(&["/c", "-Z7", "a.c"])[0].debug);
    }

    #[test]
    fn msbuild_command_line() {
        let args = "/c /Zi /nologo /W3 /WX- /diagnostics:column /sdl /O2 /Oi /GL /D NDEBUG /D _CONSOLE /D _UNICODE \
                    /D UNICODE /Gm- /EHsc /MD /GS /Gy /fp:precise /Zc:wchar_t /Zc:forScope /Zc:inline /permissive- \
                    /Fox64\\Release\\ /Fdx64\\Release\\vc143.pdb /external:W3 /Gd /TP /FC /errorReport:queue \
                    /analyze- main.cpp util.cpp";
        let args: Vec<&str> = args.split_whitespace().collect();
        let j = jobs(&args);
        assert_eq!(j.len(), 2);
        assert_eq!(j[1].output, "x64\\Release\\util.obj");
        assert!(j[0].whole_program && j[0].debug);
        assert!(!j[0].remote_args.iter().any(|a| a.starts_with("/D") || a.starts_with("/Fd") || a == "/Zi"));
        assert!(j[0].remote_args.contains(&"/analyze-".to_owned()));
        // Debug configurations default to /ZI.
        assert!(local(&["/c", "/ZI", "/JMC", "a.cpp"]).contains("edit and continue"));
        let opts = Options { zi_to_z7: true, ..Options::default() };
        let Analysis::Jobs(j) = analyze(&v(&["/c", "/ZI", "/JMC", "a.cpp"]), opts, &NOFS) else { panic!() };
        assert_eq!(j[0].remote_args, v(&["/Z7", "/JMC"]));
    }

    #[test]
    fn output_naming() {
        assert_eq!(jobs(&["/c", "dir\\foo.cpp"])[0].output, "foo.obj");
        assert_eq!(jobs(&["/c", "foo.cpp", "/Foout\\"])[0].output, "out\\foo.obj");
        assert_eq!(jobs(&["/c", "foo.cpp", "/Foout/x"])[0].output, "out/x.obj");
        assert_eq!(jobs(&["/c", "foo.cpp", "/Fo:", "x.o"])[0].output, "x.o");
        assert_eq!(jobs(&["/c", "foo.cpp", "/Fo:y.obj"])[0].output, "y.obj");
        let fs = FakeFs(&["objdir"]);
        let Analysis::Jobs(j) = analyze(&v(&["/c", "a.c", "/Foobjdir"]), Options::default(), &fs) else { panic!() };
        assert!(j[0].output == "objdir/a.obj" || j[0].output == "objdir\\a.obj");
    }

    #[test]
    fn several_sources_become_several_jobs() {
        let j = jobs(&["/c", "/MP", "/W4", "a.c", "b.cpp", "/Tpc.inl", "/Foobj\\"]);
        let outs: Vec<_> = j.iter().map(|p| p.output.as_str()).collect();
        assert_eq!(outs, ["obj\\a.obj", "obj\\b.obj", "obj\\c.obj"]);
        assert_eq!(j[2].source.lang, Lang::Cxx);
        assert_eq!(j[2].local_args, v(&["/W4", "/c", "/Foobj\\c.obj", "/Tpc.inl"]));
        assert!(local(&["/c", "a.c", "b.c", "/Foone.obj"]).contains("several sources"));
    }

    #[test]
    fn language_selection() {
        assert_eq!(jobs(&["/c", "/TP", "a.c"])[0].source.lang, Lang::Cxx);
        assert_eq!(jobs(&["/c", "/TC", "a.cpp"])[0].source.lang, Lang::C);
        assert_eq!(jobs(&["/c", "/Tc", "a.txt"])[0].source.spec(), "/Tca.txt");
        assert_eq!(jobs(&["/c", "/TP", "a.h"])[0].source.lang, Lang::Cxx);
        assert!(local(&["/c", "a.h"]).contains("not a C or C++ source"));
        assert!(local(&["/c", "a.c", "b.obj"]).contains("b.obj"));
    }

    #[test]
    fn preprocessor_options_stay_local() {
        let p = &jobs(&["/c", "/showIncludes", "/FIpch.h", "/external:I", "ext", "/external:W0", "/utf-8", "a.c"])[0];
        assert_eq!(p.remote_args, v(&["/external:W0", "/utf-8"]));
        assert_eq!(p.preprocess_args[..4], v(&["/showIncludes", "/FIpch.h", "/external:I", "ext"]));
    }

    #[test]
    fn whole_program_and_targets() {
        let p = &jobs(&["/c", "/GL", "--target=aarch64-pc-windows-msvc", "-m32", "a.c"])[0];
        assert!(p.whole_program);
        assert_eq!(p.target_args, v(&["--target=aarch64-pc-windows-msvc", "-m32"]));
        assert!(!jobs(&["/c", "/GL-", "a.c"])[0].whole_program);
    }

    #[test]
    fn precompiled_headers() {
        assert!(local(&["/c", "/Ycpch.h", "pch.cpp"]).contains("/Yc"));
        assert!(local(&["/c", "/Yupch.h", "/Fppch.pch", "a.cpp"]).contains("/Yu"));
        let Analysis::Jobs(j) = analyze(
            &v(&["/c", "/Yupch.h", "/Fppch.pch", "/FIpch.h", "a.cpp"]),
            Options { pch_expand: true, zi_to_z7: false },
            &NOFS,
        ) else {
            panic!()
        };
        assert_eq!(j[0].local_args, v(&["/FIpch.h", "/c", "/Foa.obj", "/Tpa.cpp"]));
        assert!(j[0].remote_args.is_empty());
    }

    #[test]
    fn unix_paths_are_inputs() {
        let fs = FakeFs(&["/src/a.c"]);
        let Analysis::Jobs(j) = analyze(&v(&["/c", "/src/a.c", "/Fo/out/a.obj"]), Options::default(), &fs) else {
            panic!()
        };
        assert_eq!(j[0].source.path, "/src/a.c");
        assert_eq!(j[0].output, "/out/a.obj");
        let p = &jobs(&["/c", "--", "/x/b.c"])[0];
        assert_eq!(p.source.path, "/x/b.c");
    }

    #[test]
    fn not_distributable() {
        for args in [
            &["a.c"][..],                      // compile and link
            &["/c", "a.c", "/link", "/DEBUG"], // linker options
            &["/E", "a.c"],                    // preprocess only
            &["/P", "a.c"],                    // preprocess to file
            &["/EP", "a.c"],                   // preprocess, no #line
            &["/c", "/ZI", "a.c"],             // edit and continue
            &["/c", "/clr", "a.cpp"],          // C++/CLI
            &["/c", "/analyze", "a.cpp"],      // static analysis
            &["/c", "/FAs", "a.cpp"],          // assembly listing
            &["/c", "/FRbrowse\\", "a.cpp"],   // browse info
            &["/c", "/sourceDependencies", "d.json", "a.cpp"],
            &["/c", "/Zs", "a.cpp"],             // syntax check
            &["/c", "/clang:-O3", "a.cpp"],      // raw clang options
            &["/c", "-Xclang", "-foo", "a.cpp"], // raw clang options
            &["/c"],                             // no source
            &["/c", "a.c", "/I"],                // missing value
            &["/c", "@rsp"],                     // response file not expanded
            &["/c", "/B1", "evil.dll", "a.c"],   // replaced compiler pass
        ] {
            assert!(matches!(analyze(&v(args), Options::default(), &NOFS), Analysis::Local(_)), "{args:?}");
        }
    }
}
