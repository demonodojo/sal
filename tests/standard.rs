use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use sal_compiler::compile::compile_file;
use sal_compiler::compile::CompileOptions;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

static COMPILE_LOCK: Mutex<()> = Mutex::new(());

fn standard_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        // The default test thread (2 MiB) is too small to compile standard/.
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(compile_standard_bin)
            .expect("spawn standard compile")
            .join()
            .expect("standard compile thread")
    })
    .clone()
}

fn compile_standard_bin() -> PathBuf {
    let _guard = COMPILE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = fs::remove_dir_all(root().join("target/sal-out"));
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: root(),
        skip_link: false,
    };
    let art = compile_file(&root().join("standard/main.sal"), &opts).expect("compile standard");
    let bin = art.binary.expect("standard binary");
    let copy = PathBuf::from(format!("/tmp/sal-standard-bin-{}", std::process::id()));
    fs::copy(&bin, &copy).expect("copy standard bin");
    copy
}

fn run_standard(args: &[&str]) -> std::process::Output {
    Command::new(standard_bin())
        .args(args)
        .output()
        .expect("run standard")
}

fn read_fixture(name: &str) -> String {
    fs::read_to_string(root().join("standard/fixtures").join(name)).expect("read fixture")
}

fn fix_in_temp(input: &str) -> (tempfile::TempDir, String, std::process::Output) {
    fix_with(input, &[])
}

fn fix_with(input: &str, extra: &[&str]) -> (tempfile::TempDir, String, std::process::Output) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("input.sal");
    fs::write(&path, input).expect("write temp input");
    let path_str = path.to_string_lossy().into_owned();
    let mut args = vec!["fix", path_str.as_str()];
    args.extend(extra);
    let out = run_standard(&args);
    let got = fs::read_to_string(&path).expect("read fixed file");
    (dir, got, out)
}

#[test]
fn standard_check_reports_dupstring() {
    let path = root()
        .join("standard/fixtures/dupstring_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Style/DupString"), "stderr: {err}");
}

#[test]
fn standard_check_json_includes_fix() {
    let path = root()
        .join("standard/fixtures/dupstring_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path, "--error-format", "json"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    let line = err.lines().next().expect("json line");
    let value: serde_json::Value = serde_json::from_str(line).expect("json");
    assert_eq!(value["code"], "Style/DupString");
    assert_eq!(value["fix"], "d\"hi\"");
    assert!(value["span"]["start"].is_number());
    assert!(value["span"]["end"].as_u64().unwrap() > value["span"]["start"].as_u64().unwrap());
}

#[test]
fn standard_check_clean_on_skip_fixture() {
    let path = root()
        .join("standard/fixtures/dupstring_skip_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn standard_fix_dupstring() {
    let input = read_fixture("dupstring_in.sal");
    let (dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let want = read_fixture("dupstring_out.sal");
    assert_eq!(got, want);
    let path = dir.path().join("input.sal");
    let path_str = path.to_string_lossy().into_owned();
    let out2 = run_standard(&["fix", &path_str]);
    assert_eq!(out2.status.code(), Some(0));
    let got2 = fs::read_to_string(&path).expect("read again");
    assert_eq!(got2, want);
}

#[test]
fn standard_fix_elsif() {
    let input = read_fixture("elsif_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("elsif_out.sal"));
}

#[test]
fn standard_fix_elsif_keeps_comparison() {
    let input = read_fixture("elsif_cmp_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("elsif_cmp_out.sal"));
}

#[test]
fn standard_fix_elsif_two_passes() {
    let input = read_fixture("elsif_two_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("elsif_two_out.sal"));
}

#[test]
fn standard_fix_preserves_comment() {
    let input = read_fixture("comment_survives_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("comment_survives_out.sal"));
}

#[test]
fn standard_fix_stringplus_call() {
    let input = read_fixture("stringplus_call_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("stringplus_call_out.sal"));
}

#[test]
fn standard_fix_stringplus_chain() {
    let input = read_fixture("stringplus_chain_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("stringplus_chain_out.sal"));
}

#[test]
fn standard_check_stringplus_reports() {
    let path = root()
        .join("standard/fixtures/stringplus_call_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Style/StringPlus"), "stderr: {err}");
}

#[test]
fn standard_fix_plusliteral() {
    let input = read_fixture("plusliteral_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("plusliteral_out.sal"));
}

#[test]
fn standard_check_plusliteral_reports() {
    let path = root()
        .join("standard/fixtures/plusliteral_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Style/PlusLiteral"), "stderr: {err}");
}

#[test]
fn standard_else_multi_not_auto_fixed() {
    let path = root()
        .join("standard/fixtures/else_multi_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn standard_else_tail_not_auto_fixed() {
    let input = read_fixture("else_tail_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, input);
    let path = root()
        .join("standard/fixtures/else_tail_in.sal")
        .to_string_lossy()
        .into_owned();
    let check = run_standard(&["check", &path]);
    assert_eq!(check.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&check.stderr));
}

#[test]
fn standard_check_clean_on_method_chain() {
    let path = root()
        .join("standard/fixtures/method_chain_skip_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let fixed = run_standard(&["fix", &path]);
    assert_eq!(fixed.status.code(), Some(0));
    assert_eq!(fs::read_to_string(&path).unwrap(), read_fixture("method_chain_skip_in.sal"));
}

#[test]
fn standard_fix_unusedbinding() {
    let input = read_fixture("unusedbinding_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("unusedbinding_out.sal"));
}

#[test]
fn standard_check_unusedbinding_reports() {
    let path = root()
        .join("standard/fixtures/unusedbinding_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Style/UnusedBinding"), "stderr: {err}");
}

#[test]
fn standard_fix_method() {
    let input = read_fixture("method_in.sal");
    let (dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let want = read_fixture("method_out.sal");
    assert_eq!(got, want);
    let path = dir.path().join("input.sal");
    let path_str = path.to_string_lossy().into_owned();
    let out2 = run_standard(&["fix", &path_str]);
    assert_eq!(out2.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out2.stderr));
    let got2 = fs::read_to_string(&path).expect("read again");
    assert_eq!(got2, want);
}

#[test]
fn standard_check_method_reports() {
    let path = root()
        .join("standard/fixtures/method_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Style/Method"), "stderr: {err}");
    assert!(err.contains("use .len() instead of str_len"), "stderr: {err}");
    assert!(err.contains("use List.new instead of list_new"), "stderr: {err}");
}

#[test]
fn standard_method_skip_is_clean() {
    let input = read_fixture("method_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, input);
    let path = root()
        .join("standard/fixtures/method_skip_in.sal")
        .to_string_lossy()
        .into_owned();
    let check = run_standard(&["check", &path]);
    assert_eq!(check.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&check.stderr));
}

/// A fn of the file named like a builtin is not the builtin.
#[test]
fn standard_own_fn_named_as_builtin_is_clean() {
    let input = read_fixture("own_builtin_name_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, input);
}

#[test]
fn standard_fix_and() {
    let input = read_fixture("and_in.sal");
    let (dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let want = read_fixture("and_out.sal");
    assert_eq!(got, want);
    let path = dir.path().join("input.sal");
    let path_str = path.to_string_lossy().into_owned();
    let out2 = run_standard(&["fix", &path_str]);
    assert_eq!(out2.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out2.stderr));
    let got2 = fs::read_to_string(&path).expect("read again");
    assert_eq!(got2, want);
}

#[test]
fn standard_check_and_reports() {
    let path = root()
        .join("standard/fixtures/and_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Style/And"), "stderr: {err}");
    assert!(err.contains("use && instead of nested if"), "stderr: {err}");
}

#[test]
fn standard_fix_and_or() {
    let input = read_fixture("and_or_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("and_or_out.sal"));
}

#[test]
fn standard_fix_and_two_passes() {
    let input = read_fixture("and_two_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("and_two_out.sal"));
}

#[test]
fn standard_and_skip_is_clean() {
    let input = read_fixture("and_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, input);
    let path = root()
        .join("standard/fixtures/and_skip_in.sal")
        .to_string_lossy()
        .into_owned();
    let check = run_standard(&["check", &path]);
    assert_eq!(check.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&check.stderr));
}

#[test]
fn standard_and_comment_blocks_fix() {
    let input = read_fixture("and_comment_in.sal");
    let path = root()
        .join("standard/fixtures/and_comment_in.sal")
        .to_string_lossy()
        .into_owned();
    let check = run_standard(&["check", &path]);
    assert_eq!(check.status.code(), Some(1));
    let err = String::from_utf8_lossy(&check.stderr);
    assert!(err.contains("Style/And"), "stderr: {err}");
    assert!(err.contains("comment blocks auto-fix"), "stderr: {err}");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(1), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, input);
}

/// A binding that is read (also inside `"{n}"`), or the last statement of its block (the value
/// of the block), is not an offense.
#[test]
fn standard_unusedbinding_skip_is_clean() {
    let path = root()
        .join("standard/fixtures/unusedbinding_skip_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

/// A binding of a struct declared `impl Drop` keeps the value until the end of the scope: it is
/// not an unused binding (written as a statement, it would be released at once).
#[test]
fn standard_unusedbinding_skips_drop_guard() {
    let path = root()
        .join("standard/fixtures/unusedbinding_drop_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn standard_fix_matchif_int() {
    let input = read_fixture("matchif_int_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("matchif_int_out.sal"));
}

#[test]
fn standard_fix_matchif_str() {
    let input = read_fixture("matchif_str_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("matchif_str_out.sal"));
}

#[test]
fn standard_fix_matchif_block() {
    let input = read_fixture("matchif_block_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("matchif_block_out.sal"));
    sal_compiler::parser::parse(&got).expect("fixed match must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
    let (_dir, no_newline, out) = fix_in_temp(input.trim_end());
    assert!(out.status.success());
    assert_eq!(no_newline, got);
}

// A comment at the head of the last branch stays in it; the comment of the next item stays
// outside the `match`.
#[test]
fn standard_fix_matchif_keeps_comments() {
    let input = read_fixture("matchif_comments_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("matchif_comments_out.sal"));
}

#[test]
fn standard_matchif_skip_unchanged() {
    let input = read_fixture("matchif_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("matchif_skip_out.sal"));
}

#[test]
fn standard_fix_matchif_inner() {
    let input = read_fixture("matchif_inner_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("matchif_inner_out.sal"));
}

#[test]
fn standard_fix_stdapi() {
    let input = read_fixture("stdapi_min_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, read_fixture("stdapi_min_out.sal"));
}

#[test]
fn standard_fix_range_only_middle() {
    let input = "fn main() -> String ! alloc\n    strdup(\"a\")\n    strdup(\"b\")\n    strdup(\"c\")\n";
    let start = input.find("strdup(\"b\")").expect("middle call");
    let end = start + "strdup(\"b\")".len();
    let start_s = start.to_string();
    let end_s = end.to_string();
    let (_dir, got, out) = fix_with(input, &["--start", &start_s, "--end", &end_s]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        got,
        "fn main() -> String ! alloc\n    strdup(\"a\")\n    d\"b\"\n    strdup(\"c\")\n"
    );
}

#[test]
fn standard_fix_range_second_pass_stays_inside() {
    let input = "\
fn keep() -> String ! alloc
    strdup(\"z\")

fn touch() -> Int
    if a
        1
    else
        if b
            2
        else
            3
";
    let start = input.find("fn touch").expect("second fn");
    let start_s = start.to_string();
    let end_s = input.len().to_string();
    let (_dir, got, out) = fix_with(input, &["--start", &start_s, "--end", &end_s]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        got,
        "\
fn keep() -> String ! alloc
    strdup(\"z\")

fn touch() -> Int
    if a
        1
    elsif b
        2
    else
        3
"
    );
}

#[test]
fn standard_fix_constfn() {
    let input = read_fixture("constfn_in.sal");
    let (dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let want = read_fixture("constfn_out.sal");
    assert_eq!(got, want);
    let path = dir.path().join("input.sal");
    let path_str = path.to_string_lossy().into_owned();
    let out2 = run_standard(&["fix", &path_str]);
    assert_eq!(out2.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out2.stderr));
    let got2 = fs::read_to_string(&path).expect("read again");
    assert_eq!(got2, want);
}

#[test]
fn standard_check_constfn_reports() {
    let path = root()
        .join("standard/fixtures/constfn_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Style/ConstFn"), "stderr: {err}");
    assert!(err.contains("use a module constant instead of TK_EOF"), "stderr: {err}");
    assert!(err.contains("call the module constant TK_EOF"), "stderr: {err}");
}

#[test]
fn standard_constfn_skip_is_clean() {
    let input = read_fixture("constfn_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, input);
    let path = root()
        .join("standard/fixtures/constfn_skip_in.sal")
        .to_string_lossy()
        .into_owned();
    let check = run_standard(&["check", &path]);
    assert_eq!(check.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&check.stderr));
}

#[test]
fn standard_fix_range_rejects_bad_args() {
    let input = read_fixture("dupstring_in.sal");
    let (_dir, got, out) = fix_with(&input, &["--start"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(got, input);
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
}

#[test]
fn standard_lexer_rstring_ok() {
    let path = root()
        .join("standard/fixtures/rstring_lex_in.sal")
        .to_string_lossy()
        .into_owned();
    let out = run_standard(&["check", &path]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn standard_fix_method_with_mapping_arguments() {
    let input = read_fixture("method_mapping_in.sal");
    let want = read_fixture("method_mapping_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("fixed mapping arguments must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_fix_stdapi_nested_arguments() {
    let input = read_fixture("stdapi_nested_in.sal");
    let want = read_fixture("stdapi_nested_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_stdapi_skips_wrong_arity_and_comments() {
    let input = read_fixture("stdapi_nested_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_fix_empty_map_with_explicit_type() {
    let input = read_fixture("empty_map_in.sal");
    let want = read_fixture("empty_map_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("typed empty literals must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_empty_map_requires_matching_annotation() {
    let input = read_fixture("empty_map_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_method_keeps_comments_in_mapping_arguments() {
    let input = "fn main() -> Int ! alloc\n    list_push(xs, {a: 1, # keep\n        b: 2})\n    0\n";
    let (_dir, got, out) = fix_in_temp(input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_fix_mapping_membership_literals() {
    let input = read_fixture("membership_in.sal");
    let want = read_fixture("membership_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("membership operators must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_membership_does_not_reorder_effectful_operands() {
    let input = read_fixture("membership_effects_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, read_fixture("membership_effects_out.sal"));
    assert!(!got.contains(" in "));
}

#[test]
fn standard_membership_keeps_shadowed_builtin() {
    let input = "fn dict_has(a: Int, b: Int) -> Bool\n    a == b\n\nfn main() -> Bool\n    d = 2\n    dict_has(d, 1)\n";
    let (_dir, got, out) = fix_in_temp(input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_fix_mapping_delete_literals() {
    let input = read_fixture("delete_map_in.sal");
    let want = read_fixture("delete_map_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("delete expressions must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_mapping_operator_fixtures_preserve_execution() {
    // These are actual SAL programs rather than token-only examples.
    // Compile and run both sides of each rewrite, checking the result by hand.
    for stem in ["membership", "delete_map", "write_map", "map_literal", "map_comprehension", "map_merge"] {
        for suffix in ["in", "out"] {
            let path = root().join("standard/fixtures").join(format!("{stem}_{suffix}.sal"));
            let opts = CompileOptions {
                toolchain: Default::default(),
                output: None,
                release: false,
                instrument: false,
                device: "cpu".into(),
                project_root: root(),
                skip_link: false,
            };
            let art = compile_file(&path, &opts).expect("compile mapping fixture");
            let result = Command::new(art.binary.expect("fixture binary"))
                .output()
                .expect("run mapping fixture");
            assert_eq!(result.status.code(), Some(42), "{path:?}");
            assert!(result.stdout.is_empty(), "{path:?}");
        }
    }
}

#[test]
fn standard_fix_mapping_write_literals() {
    let input = read_fixture("write_map_in.sal");
    let want = read_fixture("write_map_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("indexed assignments must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_mapping_write_preserves_evaluation_and_expression_context() {
    let input = read_fixture("write_map_effects_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, read_fixture("write_map_effects_out.sal"));
}

#[test]
fn standard_fix_mapping_construction_literal() {
    let input = read_fixture("map_literal_in.sal");
    let want = read_fixture("map_literal_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("merged mapping literal must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_map_literal_preserves_barriers() {
    let input = read_fixture("map_literal_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_fix_mapping_range_comprehension() {
    let input = read_fixture("map_comprehension_in.sal");
    let want = read_fixture("map_comprehension_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("range comprehension must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_map_comprehension_skips_effects_and_extra_statements() {
    let input = read_fixture("map_comprehension_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_fix_mapping_union_and_spread() {
    let input = read_fixture("map_merge_in.sal");
    let want = read_fixture("map_merge_out.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(got, want);
    sal_compiler::parser::parse(&got).expect("union and spread must parse");
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, got);
}

#[test]
fn standard_map_merge_skips_unknown_receivers_and_effectful_operands() {
    let input = read_fixture("map_merge_skip_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_map_merge_preserves_trailing_comment() {
    let input = read_fixture("map_merge_comment_in.sal");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success());
    assert_eq!(got, read_fixture("map_merge_comment_out.sal"));
}

#[test]
fn standard_lexer_repeated_indent_and_dedent() {
    // A wide source with a shallow stack used to retain one dead entry per
    // block. Exercise dedents, a second level, and the final sentinel.
    let mut input = String::from("fn main() -> Int ! alloc\n");
    let mut want = input.clone();
    for _ in 0..256 {
        input.push_str("    if yes\n        if again\n            strdup(\"x\")\n    noop()\n");
        want.push_str("    if yes\n        if again\n            d\"x\"\n    noop()\n");
    }
    input.push_str("    0\n");
    want.push_str("    0\n");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, want);
}

#[test]
fn standard_stdapi_keeps_local_and_qualified_calls() {
    let input = "fn read_fd(a: Int, b: Int, c: Int) -> Int\n    a + b + c\n\nfn main() -> Int\n    read_fd(1, 2, 3)\n    other.close_fd(1)\n    0\n";
    let (_dir, got, out) = fix_in_temp(input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_assemble_many_patches_in_original_byte_order() {
    // Mix shortened, lengthened and nested patches, with a multibyte
    // comment between them. The nested call is fixed on subsequent passes.
    let mut input = String::from("fn main() -> Int ! alloc\n");
    let mut want = input.clone();
    for _ in 0..128 {
        input.push_str("    strdup(\"a\") # café\n    str_len(str_slice(s, 0, 1))\n    int_to_str(77)\n");
        want.push_str("    d\"a\" # café\n    s.slice(0, 1).len()\n    (77).to_str()\n");
    }
    input.push_str("    0\n");
    want.push_str("    0\n");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, want);
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, want);
}

#[test]
fn standard_assemble_ranged_patches_with_utf8_and_multiple_passes() {
    let input = "fn main() -> Int ! alloc\n    strdup(\"outside\") # café\n    str_len(str_slice(s, 0, 1))\n    int_to_str(77)\n    strdup(\"outside\")\n    0\n";
    let lo = input.find("str_len").unwrap().to_string();
    let hi = (input.find("int_to_str(77)").unwrap() + "int_to_str(77)".len()).to_string();
    let (_dir, got, out) = fix_with(input, &["--start", &lo, "--end", &hi]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(got, "fn main() -> Int ! alloc\n    strdup(\"outside\") # café\n    s.slice(0, 1).len()\n    (77).to_str()\n    strdup(\"outside\")\n    0\n");
}

#[test]
fn standard_shared_argument_scanner_nested_delimiters() {
    let input = "fn main() -> Int ! alloc\n    list_push(xs, {a: f(1, [2, 3]), b: \"x,y)]}\"})\n    read_fd(f({a: 1, b: 2}), buf, g(1, 2))\n    0\n";
    let want = "fn main() -> Int ! alloc\n    xs.push({a: f(1, [2, 3]), b: \"x,y)]}\"})\n    Fd.new(f({a: 1, b: 2})).read(buf, g(1, 2))\n    0\n";
    let (_dir, got, out) = fix_in_temp(input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, want);
}

#[test]
fn standard_shared_argument_scanner_rejects_malformed_calls() {
    // The style lexer is not a full parser. Even invalid source must not
    // be "fixed" by interpreting a missing argument as a real argument.
    let input = "fn main() -> Int\n    list_push(xs,)\n    list_push(, v)\n    read_fd(1, , 2)\n    close_fd(1,)\n    list_push(xs, {a: (1}))\n    read_fd({a: [1}, 2], buf, 3)\n    0\n";
    let (_dir, got, out) = fix_in_temp(input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, input);
}

#[test]
fn standard_constant_dependency_sets_preserve_order_and_fixed_point() {
    // Declarations are deliberately in reverse dependency order.
    // The set is only used for membership, never for diagnostic ordering.
    let mut input = String::from("BASE = 1\n\n");
    let mut want = input.clone();
    for i in (0..64).rev() {
        let dep = if i == 0 {
            String::from("BASE")
        } else {
            format!("C_{}()", i - 1)
        };
        input.push_str(&format!("fn C_{i}() -> Int\n    {dep} + 1\n\n"));
        want.push_str(&format!("C_{i} = {} + 1\n\n", dep.trim_end_matches("()")));
    }
    input.push_str("fn main() -> Int\n    C_63() + C_0()\n");
    want.push_str("fn main() -> Int\n    C_63 + C_0\n");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, want);
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, want);
}

#[test]
fn standard_shared_definition_index_keeps_generic_and_spaced_declarations() {
    let input = "fn str_len (x: Int) -> Int\n    x\n\nfn read_fd[T](a: T, b: Int, c: Int) -> Int\n    b + c\n\nfn main() -> Int\n    str_len(42)\n    read_fd(1, 2, 3)\n    0\n";
    let (_dir, got, out) = fix_in_temp(input);
    assert!(out.status.success());
    assert_eq!(got, input);
}

#[test]
fn standard_mapping_index_preserves_operator_eligibility() {
    let mut input = String::from("fn main() -> Int ! alloc\n    other.dict_has(d, \"x\")\n");
    let mut want = input.clone();
    for _ in 0..128 {
        input.push_str("    dict_has(d, \"x\")\n    dict_remove(d, \"y\")\n");
        want.push_str("    d.has(\"x\")\n    (delete d[\"y\"])\n");
    }
    input.push_str("    0\n");
    want.push_str("    0\n");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, want);
}

#[test]
fn standard_unusedbinding_reference_index_is_per_item() {
    let input = "fn first() -> Int ! alloc\n    shared = make()\n    keep = make()\n    print_str(f\"#{keep}\")\n    0\n\nfn second() -> Int ! alloc\n    shared = make()\n    use(shared)\n    0\n";
    let want = "fn first() -> Int ! alloc\n    make()\n    keep = make()\n    print_str(f\"#{keep}\")\n    0\n\nfn second() -> Int ! alloc\n    shared = make()\n    use(shared)\n    0\n";
    let (_dir, got, out) = fix_in_temp(input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, want);
}

#[test]
fn standard_unusedbinding_reference_index_many_candidates() {
    let mut input = String::from("fn main() -> Int ! alloc\n");
    let mut want = input.clone();
    for i in 0..128 {
        input.push_str(&format!("    unused_{i} = make()\n    used_{i} = make()\n    consume(used_{i})\n"));
        want.push_str(&format!("    make()\n    used_{i} = make()\n    consume(used_{i})\n"));
    }
    input.push_str("    0\n");
    want.push_str("    0\n");
    let (_dir, got, out) = fix_in_temp(&input);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(got, want);
    let (_dir, again, out) = fix_in_temp(&got);
    assert!(out.status.success());
    assert_eq!(again, want);
}

#[test]
fn standard_name_index_protocol_supports_dict_and_tree_map() {
    // Exercise both implementations through the exact generic helper used
    // by ConstFn, rather than a separate copy of the protocol logic.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("index.sal");
    let util = root().join("standard/util.sal");
    let tree = root().join("std/collections/tree_map.sal");
    let source = format!(
        "import \"{}\"\nimport \"{}\"\n\nfn main() -> Int ! alloc\n    let d: Dict[String, Int] = {{a: 1}}\n    let t: TreeMap[String, Int] = {{a: 1}}\n    if name_index_has(&d, &\"a\") && name_index_has(&t, &\"a\") && !name_index_has(&t, &\"missing\")\n        42\n    else\n        1\n",
        util.display(), tree.display()
    );
    fs::write(&path, source).expect("write protocol test");
    let opts = CompileOptions {
        toolchain: Default::default(), output: None, release: false,
        instrument: false, device: "cpu".into(), project_root: root(), skip_link: false,
    };
    let art = compile_file(&path, &opts).expect("compile generic index");
    let result = Command::new(art.binary.expect("binary")).output().expect("run index");
    assert_eq!(result.status.code(), Some(42));
}
