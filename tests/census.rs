//! 身份判定 Census：指纹身份不得走派生 `==`。
//!
//! 身份是否指向同一目标只由 [`Fingerprint::matches`]（以及
//! [`StrongFingerprint`]/[`DeclaredIdentity`] 上的同名方法）判定；两个不可用等级
//! 指纹按派生相等会被判成同一目标，正是本闸要堵的缺陷。
//!
//! 类型层替代：`Fingerprint` 及其包装身份类型不实现 `PartialEq`/`Eq`，因此对身份值
//! 使用 `==`/`!=`、放进 `HashMap`/`BTreeMap`/`HashSet` 作键在编译期就过不了。本闸在
//! 文本面枚举剩余可回潮形态：派生被加回、显式构造子参与比较或作集合键、断言直接比较
//! 身份值；新增一处即红。
//!
//! 类型表达不了的部分：编译器只在具体使用点报类型错误，无法阻止后人把派生重新加回
//! 类型定义上；派生面与显式构造子用法由本文本闸登记。

use std::path::Path;

mod support;

/// 身份家族类型名；`Strength` 只是等级判别式，不在此列。
const FAMILY: &[&str] = &[
    "Fingerprint",
    "StrongFingerprint",
    "DeclaredIdentity",
    "WriteIdentity",
];

/// 身份家族的构造子路径前缀。
const CONSTRUCTORS: &[&str] = &[
    "Fingerprint::",
    "StrongFingerprint::",
    "DeclaredIdentity::",
    "WriteIdentity::",
];

/// 构造子后紧跟这些取值访问器时，被比较的不是身份值本身（等级、字节、声明标记等）。
const NON_IDENTITY_ACCESSORS: &[&str] = &[
    ".strength(",
    ".bytes(",
    ".is_declared(",
    ".source_flags(",
    ".try_strong(",
    ".matches(",
];

#[test]
fn identity_types_do_not_derive_equality_and_are_not_compared_by_operator() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    let sources = support::rust_sources(base, true, &mut errors)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        audit(path, source, &mut errors);
    }
    assert!(errors.is_empty(), "身份比较回潮：\n{}", errors.join("\n"));
}

/// 身份接受判定只允许一份实现：[`Fingerprint::accepts`]。
///
/// 计划身份与这次观测是否互认，规则只能收在 core 的 `accepts` 里；任何在应用或平台
/// 层把 `.matches(` 与 `.is_declared()` 重新拼一遍的函数，都会与这份规则分叉。两层
/// 口径相反时，受控声明身份的目标会被误判成已变，因此同一函数体里两者同现即红，
/// 除 `accepts` 外不留例外。
#[test]
fn identity_acceptance_lives_in_one_predicate() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = support::root_src_and_crates(base);
    let sources = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        audit_acceptance_split(path, source, &mut errors);
    }
    assert!(
        errors.is_empty(),
        "身份接受规则分叉：\n{}",
        errors.join("\n")
    );
}

fn audit_acceptance_split(path: &Path, source: &str, errors: &mut Vec<String>) {
    let code = support::code_only(&support::non_test_code(source));
    let relative = path
        .strip_prefix(env!("CARGO_MANIFEST_DIR"))
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    for (name, body) in function_bodies(&code) {
        if body.contains(".matches(") && body.contains(".is_declared()") {
            let allowed = relative == "crates/core/src/fingerprint.rs" && name == "accepts";
            if !allowed {
                errors.push(format!(
                    "{relative}::{name} 在同一函数体内重新组合 `matches()` 与 `is_declared()`；身份接受判定必须走 `Fingerprint::accepts()`"
                ));
            }
        }
    }
}

/// "占用末端越过可用末端"只在 `Resizable::last_usable()` 一处判定。
///
/// 同一事实只核对一次：上游给出已核对的可用末端后，`free_right`、`relocation_tail`
/// 等下游只做距离计算，不再各自比较占用末端是否越界；分叉出第二份判据，两层会给出
/// 相反的拒绝口径。
#[test]
fn occupied_end_past_usable_is_checked_only_in_last_usable() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let decide_root = base.join("src/app/decide");
    let sources = support::collect_text(
        &[decide_root],
        &support::WalkOptions::rust_text_track_errors(),
    )
    .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        audit_usable_boundary(path, source, &mut errors);
    }
    assert!(
        errors.is_empty(),
        "可用末端越界判据分叉：\n{}",
        errors.join("\n")
    );
}

fn audit_usable_boundary(path: &Path, source: &str, errors: &mut Vec<String>) {
    let code = support::code_only(&support::non_test_code(source));
    let relative = path
        .strip_prefix(env!("CARGO_MANIFEST_DIR"))
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    for (name, body) in function_bodies(&code) {
        if name == "last_usable" {
            continue;
        }
        if body_flags_past_usable(name, body) {
            errors.push(format!(
                "{relative}::{name} 复核了占用末端越过 last usable；该判定只允许在 `last_usable()` 一处"
            ));
        }
    }
}

/// 允许把"请求末端 / 搬迁计划末端"与可用末端比较的函数。
///
/// 这几个函数里的 `end`、`new_end` 是被请求出来的新末端，不是表里已有分区的占用末端；
/// 按标识符无法区分两者，只能按归属放行。
const END_REQUEST_OWNERS: &[&str] = &["resolve_end", "plan_relocations"];

/// 函数体里是否存在"占用末端 >/>= last_usable"的比较。选中分区末端与请求/计划末端
/// 对可用末端的比较属于各自独立的判据，不计在内。
fn body_flags_past_usable(name: &str, body: &str) -> bool {
    for line in body.lines() {
        let Some(rel) = line.find("last_usable") else {
            continue;
        };
        let before = &line[..rel];
        let Some(op_pos) = before.rfind(['>', '<']) else {
            continue;
        };
        let op = before[op_pos..].trim_start_matches('=').trim();
        if !matches!(op, ">" | ">=") {
            continue;
        }
        let operand = before[..op_pos]
            .trim()
            .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
            .next()
            .unwrap_or("");
        let allowed = match operand {
            // 选中分区末端与搬迁后的起点：不可能是"表里占用末端"，无处歧义。
            "old_end" | "new_start" => true,
            // 请求末端与搬迁计划末端：只有拥有该判据的函数才允许比较。
            "end" | "new_end" => END_REQUEST_OWNERS.contains(&name),
            _ => false,
        };
        if !allowed {
            return true;
        }
    }
    false
}

/// 切出生产源码里每个函数的函数体：返回 `(函数名, 函数体)`。
///
/// 按 `fn ` 关键字定位签名，花括号配深取函数体；无函数体的 trait 声明直接跳过。
fn function_bodies(code: &str) -> Vec<(&str, &str)> {
    let mut bodies = Vec::new();
    let mut rest = code;
    while let Some(fn_at) = rest.find("fn ") {
        let after = &rest[fn_at + 3..];
        let Some(paren) = after.find('(') else { break };
        let name = after[..paren].trim().split('<').next().unwrap_or("").trim();
        let Some(brace_rel) = after[paren..].find('{') else {
            rest = after;
            continue;
        };
        let at = paren + brace_rel;
        let body = support::block_body(&after[at..]);
        bodies.push((name, body));
        rest = &after[at + body.len() + 2..];
    }
    bodies
}

fn audit(path: &Path, source: &str, errors: &mut Vec<String>) {
    let code = support::code_only(source);
    let relative = path
        .strip_prefix(env!("CARGO_MANIFEST_DIR"))
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");

    derive_ban(&code, &relative, errors);

    for (line_index, line) in code.lines().enumerate() {
        let line_number = line_index + 1;
        if bare_identity_constructor(line) {
            if line.contains("==") || line.contains("!=") {
                errors.push(format!(
                    "{relative}:{line_number} 身份构造子参与 `==`/`!=` 比较；身份判定必须走 `matches()`：{line}"
                ));
            }
            if line.contains("assert_eq!") || line.contains("assert_ne!") {
                errors.push(format!(
                    "{relative}:{line_number} 断言直接比较身份值；应按 `matches()` 或逐字段核对：{line}"
                ));
            }
        }
        if mentions_family_name(line)
            && (line.contains("HashMap<")
                || line.contains("BTreeMap<")
                || line.contains("HashSet<"))
        {
            errors.push(format!(
                "{relative}:{line_number} 身份类型被用作集合键；身份不能进集合判重：{line}"
            ));
        }
    }
}

/// 家族类型的 `#[derive(...)]` 不得列出 `PartialEq`/`Eq`。
fn derive_ban(code: &str, relative: &str, errors: &mut Vec<String>) {
    let mut lines = code.lines();
    while let Some(line) = lines.next() {
        let Some(derive) = line.trim().strip_prefix("#[derive(") else {
            continue;
        };
        let derive = derive.trim_end_matches(']');
        // 找紧随其后的项名；derive 与项之间允许空行与其它属性。
        let mut item_name: Option<&str> = None;
        for following in lines.by_ref() {
            let trimmed = following.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let head = trimmed
                .strip_prefix("pub(crate) ")
                .or_else(|| trimmed.strip_prefix("pub "))
                .unwrap_or(trimmed);
            if let Some(rest) = head.strip_prefix("struct ") {
                item_name = Some(rest.split([' ', '<', '{', '(']).next().unwrap_or(rest));
            } else if let Some(rest) = head.strip_prefix("enum ") {
                item_name = Some(rest.split([' ', '<', '{', '(']).next().unwrap_or(rest));
            }
            break;
        }
        let Some(name) = item_name else { continue };
        if FAMILY.contains(&name) && (derive.contains("PartialEq") || derive.contains("Eq")) {
            errors.push(format!(
                "{relative}：身份类型 `{name}` 的 derive 列出了 `PartialEq`/`Eq`；身份比较只能走 `matches()`"
            ));
        }
    }
}

/// 行内是否出现“裸身份值”构造子：构造子没有被取值访问器紧接着取走非身份字段。
fn bare_identity_constructor(line: &str) -> bool {
    CONSTRUCTORS.iter().any(|marker| {
        let Some(at) = line.find(marker) else {
            return false;
        };
        let after = &line[at + marker.len()..];
        // 构造子实参收尾后若紧跟取值访问器，被比较的是等级/字节等字段，不是身份值。
        let closes = after.find(')').map(|close| &after[close + 1..]);
        match closes {
            Some(after_paren) => !NON_IDENTITY_ACCESSORS
                .iter()
                .any(|accessor| after_paren.starts_with(accessor)),
            None => true,
        }
    })
}

fn mentions_family_name(line: &str) -> bool {
    FAMILY.iter().any(|name| line.contains(*name))
}

/// 校验/核对路径不得用"读不到就放行"的默认值。
///
/// 三类形状各自对应一种逃逸：`unwrap_or(1)` 让缺失的分配单元退化成可放行的 1；
/// trait 默认体给出 `Ok(Occupancy::Idle)` 让新宿主免于表态；`verify`/`check`/`audit`
/// 函数在没有依据时 `return Ok(Vec::new())`，把"无法核对"折成"没有要核对的"。
/// 发现一处即红，不留白名单。
#[test]
fn verification_paths_never_default_to_passing() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = support::root_src_and_crates(base);
    let sources = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        let relative = support::relative_path(base, path);
        let code = support::code_only(&support::non_test_code(source));
        if code.contains("unwrap_or(1)") {
            errors.push(format!(
                "{relative} 用 `unwrap_or(1)` 为缺失的核对依据补默认值；读不到依据必须拒绝"
            ));
        }
        if relative == "src/platform/mod.rs" && code.contains("Ok(Occupancy::Idle)") {
            errors.push(format!(
                "{relative} 的 trait 默认体把占用判成空闲；每个宿主必须显式表态"
            ));
        }
        for (name, body) in function_bodies(&code) {
            let audited = ["verify", "check", "audit"]
                .iter()
                .any(|needle| name.contains(needle));
            if audited && body.contains("return Ok(Vec::new())") {
                errors.push(format!(
                    "{relative}::{name} 在核对路径上以空结果放行；无法核对必须拒绝"
                ));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "核对路径出现放行式默认值：\n{}",
        errors.join("\n")
    );
}

/// 记录原像的完整性只由 core 的 [`Preimage::verify`] 判定。
///
/// 执行层若重新拼长度、摘要比较，就与决策层各持一份口径；两层对同一坏原像
/// 给出相反结论时，计划会带着不可回放的字节进入写路径。执行层只允许调用谓词。
#[test]
fn recorded_preimage_integrity_lives_in_one_core_predicate() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = [base.join("src/app/execute")];
    let sources = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    for (path, source) in &sources {
        let relative = support::relative_path(base, path);
        let code = support::code_only(&support::non_test_code(source));
        for needle in ["content_digest16", "preimage.digest", "region.digest"] {
            if code.contains(needle) {
                errors.push(format!(
                    "{relative} 重新拼了原像完整性判据 `{needle}`；必须调用 core 的 `Preimage::verify`"
                ));
            }
        }
    }
    let frame = std::fs::read_to_string(base.join("crates/core/src/record/frame.rs"))
        .expect("读取记录帧源码");
    if !frame.contains("pub fn verify(&self)") {
        errors.push("core 的 Preimage 缺少唯一的 `verify` 谓词".to_owned());
    }
    assert!(
        errors.is_empty(),
        "原像完整性判据分叉：\n{}",
        errors.join("\n")
    );
}

/// 外部程序的结局只能是三态，且每次运行都受命令级时限约束。
///
/// "结局不可知"必须能表达为一种状态，而不是从退出码缺失里推断；等待子进程
/// 必须有期限，裸 `wait_with_output` 会让一个卡死的工具永久挂起本命令。
#[test]
fn external_tool_outcomes_are_three_state_and_deadline_bound() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = support::root_src_and_crates(base);
    let sources = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut errors = Vec::new();
    let mut definitions = 0;
    for (path, source) in &sources {
        let relative = support::relative_path(base, path);
        let code = support::code_only(&support::non_test_code(source));
        definitions += code.matches("enum ToolOutcome").count();
        for (needle, why) in [
            ("code: Option<i32>", "退出码又被折回可缺失的两态"),
            ("run.code", "调用点又按退出码而非结局判定"),
            ("wait_with_output(", "等待子进程时没有时限"),
        ] {
            if code.contains(needle) {
                errors.push(format!("{relative} 出现了 `{needle}`：{why}"));
            }
        }
    }
    if definitions != 1 {
        errors.push(format!(
            "三态结局应当只有一处定义，实际找到 {definitions} 处"
        ));
    }
    assert!(
        errors.is_empty(),
        "外部命令结局形状回潮：\n{}",
        errors.join("\n")
    );
}

/// 记录链豁免构造口：方法名、定义锚点与调用锚点使用同一登记表。
/// 每个锚点都带紧随名称的 `(`，基础版不会匹配 `_with_occupancy` 版。
const RECOVERY_CONSTRUCTORS: &[(&str, &str, &str)] = &[
    (
        "recover_write",
        "pub fn recover_write(",
        "Plan::recover_write(",
    ),
    (
        "recover_write_with_occupancy",
        "pub fn recover_write_with_occupancy(",
        "Plan::recover_write_with_occupancy(",
    ),
];

fn non_exempt_recovery_calls(relative: &str, code: &str) -> Vec<String> {
    if relative == "src/app/decide/admission/undo.rs"
        || relative.starts_with("src/app/execute/undo/")
    {
        return Vec::new();
    }
    RECOVERY_CONSTRUCTORS
        .iter()
        .filter(|(_, _, call)| code.contains(call))
        .map(|(name, _, _)| {
            format!(
                "{relative} 使用了记录链豁免构造口 `Plan::{name}`；该出口只服务于 undo/recover 判定"
            )
        })
        .collect()
}

/// 写计划的整表摘要只能由构造口强制，豁免口只有记录链构造口。
///
/// 判定层产出的写计划在构造期携带整表摘要；回滚/回放的写计划以记录链为凭据。
/// 任何事后补绑定整表摘要的构造口若重新出现，判定层就能再次产出"先有写计划、
/// 凭据后补"的中间态。
#[test]
fn write_plans_carry_the_table_stamp_or_use_the_record_chain_exemption() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut errors = Vec::new();
    let roots = support::root_src_and_crate_srcs(base, &mut errors);
    let sources = support::collect_text(&roots, &support::WalkOptions::rust_text_track_errors())
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    let mut recover_definitions = vec![0usize; RECOVERY_CONSTRUCTORS.len()];
    for (path, source) in &sources {
        let relative = support::relative_path(base, path);
        let code = support::code_only(&support::non_test_code(source));
        if code.contains("with_stamp") {
            errors.push(format!(
                "{relative} 重新引入了事后绑定整表摘要的 `with_stamp`；摘要必须在 `Plan::write` 构造期给出"
            ));
        }
        if relative == "src/app/decide/plan/model.rs" {
            errors.extend(plan_write_constructor_errors(source));
            if !code.contains("pub fn write(") || !code.contains("context: WriteContext,") {
                errors.push(
                    "src/app/decide/plan/model.rs 的 `Plan::write` 未把完整写前上下文作为必填参数"
                        .to_owned(),
                );
            }
            for field in [
                "stamp: TableStamp",
                "occupancy: OccupancySnapshot",
                "geometry: GeometryExpectation",
            ] {
                if !code.contains(field) {
                    errors.push(format!(
                        "src/app/decide/plan/model.rs 的 WriteContext 缺少 `{field}`；写前快照不能退回可缺失值"
                    ));
                }
            }
            for (index, (_, definition, _)) in RECOVERY_CONSTRUCTORS.iter().enumerate() {
                recover_definitions[index] += code.matches(definition).count();
            }
        } else {
            errors.extend(non_exempt_recovery_calls(&relative, &code));
        }
    }
    for ((name, _, _), count) in RECOVERY_CONSTRUCTORS.iter().zip(recover_definitions) {
        if count != 1 {
            errors.push(format!(
                "记录链豁免构造口 `{name}` 应恰有一处定义，实际找到 {count} 处"
            ));
        }
    }
    assert!(
        errors.is_empty(),
        "写计划摘要凭据回潮：\n{}",
        errors.join("\n")
    );
}

/// `Plan::write` 构造口本身不得被无上下文或记录链恢复 shape 旁路，也不得再出现
/// 不带写前上下文的 `external` 写计划构造口。
fn plan_write_constructor_errors(model_source: &str) -> Vec<String> {
    let code = support::code_only(&support::non_test_code(model_source));
    let mut errors = Vec::new();
    if code.contains("fn external(") {
        errors.push("model.rs 不得保留不带写前上下文的 `external` 构造口".to_owned());
    }
    let Some(sig_at) = code.find("pub fn write(") else {
        errors.push("model.rs 缺少 `pub fn write(` 构造口".to_owned());
        return errors;
    };
    let Some(open_rel) = code[sig_at..].find('{') else {
        errors.push("`Plan::write` 签名后缺少函数体".to_owned());
        return errors;
    };
    let open = sig_at + open_rel;
    let mut depth = 0usize;
    let mut close = None;
    for (index, byte) in code.bytes().enumerate().skip(open) {
        if byte == b'{' {
            depth += 1;
        } else if byte == b'}' {
            depth -= 1;
            if depth == 0 {
                close = Some(index);
                break;
            }
        }
    }
    let Some(close) = close else {
        errors.push("`Plan::write` 函数体括号未闭合".to_owned());
        return errors;
    };
    let header = &code[sig_at..open];
    let item = &code[sig_at..=close];
    if !header.contains("context: WriteContext")
        || header.contains("context: Option")
        || header.contains("Option<WriteContext>")
    {
        errors.push("`Plan::write` 的 `context` 参数必须是非 Option 的 `WriteContext`".to_owned());
    }
    if !item.contains("ExecutionShape::Recovery(") || !item.contains("PlanIncompatibleSteps") {
        errors
            .push("`Plan::write` 必须在构造口拒绝 `ExecutionShape::Recovery` 步骤组合".to_owned());
    }
    errors
}

#[test]
fn plan_write_gate_rejects_synthetic_bypasses() {
    let clean = r#"
        impl Plan {
            pub fn write(steps: Vec<Step>, context: WriteContext) -> Result<Self, Refusal> {
                let shape = check(steps, context)?;
                if matches!(shape, ExecutionShape::Recovery(_)) {
                    return Err(Refusal::PlanIncompatibleSteps { why: "x".to_owned() });
                }
                Ok(Plan)
            }
        }
    "#;
    assert!(
        plan_write_constructor_errors(clean).is_empty(),
        "干净样本应通过：{:?}",
        plan_write_constructor_errors(clean)
    );

    let external = format!(
        "{clean}\nimpl Plan {{ pub fn external(steps: Vec<Step>) -> Result<Plan, Refusal> {{ Ok(Plan) }} }}\n"
    );
    assert!(
        plan_write_constructor_errors(&external)
            .iter()
            .any(|error| error.contains("external")),
        "合成负例：重新引入 `Plan::external` 必须被闸拒绝"
    );

    let optional_context = clean.replace("context: WriteContext", "context: Option<WriteContext>");
    assert!(
        plan_write_constructor_errors(&optional_context)
            .iter()
            .any(|error| error.contains("WriteContext")),
        "合成负例：`context` 退回 Option 必须被闸拒绝"
    );

    let no_recovery_guard = clean.replace(
        "if matches!(shape, ExecutionShape::Recovery(_)) {\n                    return Err(Refusal::PlanIncompatibleSteps { why: \"x\".to_owned() });\n                }",
        "",
    );
    assert_ne!(no_recovery_guard, clean, "负例替换必须命中恢复拒绝块");
    assert!(
        plan_write_constructor_errors(&no_recovery_guard)
            .iter()
            .any(|error| error.contains("Recovery")),
        "合成负例：删掉 Recovery shape 拒绝必须被闸拒绝"
    );
}

#[test]
fn recovery_call_audit_names_each_constructor_separately() {
    let occupancy_call = "fn f() { Plan::recover_write_with_occupancy(steps, id, occupancy); }";
    assert!(
        non_exempt_recovery_calls("src/app/decide/admission/replay.rs", occupancy_call)
            .iter()
            .any(|error| error.contains("recover_write_with_occupancy")),
        "第二个构造口的非豁免调用必须被报告"
    );
    assert!(
        non_exempt_recovery_calls("src/app/decide/admission/undo.rs", occupancy_call).is_empty(),
        "既有 undo 判定入口仍按路径豁免"
    );
    assert!(
        non_exempt_recovery_calls("src/app/execute/undo/tests.rs", occupancy_call).is_empty(),
        "undo 执行测试仍按既有规则豁免"
    );
    assert!(
        non_exempt_recovery_calls(
            "src/app/decide/admission/replay.rs",
            "fn f() { Plan::recover_write(steps, id); }"
        )
        .iter()
        .any(|error| error.contains("`Plan::recover_write`")),
        "基础构造口仍单独受检"
    );
}
