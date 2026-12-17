//! Independent, deliberately small post-lowering executable gate.
//! The AST verifier cannot establish that lowering or fusion introduced no
//! privileged operations. Until the runtime bridge exists, admit only the
//! scalar IR subset below. This is not a verifier of final machine code.
use crate::diag::{Diagnostic, ErrorCode};
use crate::ir::{IrInst, IrModule};
use std::collections::{BTreeMap, BTreeSet};
use crate::capabilities::{Capability, CapabilitySet};

/// Only constructed from compiler-validated lexical declarations.
#[derive(Default)]
pub(crate) struct RuntimeAuthority {
    coarse: BTreeMap<String, CapabilitySet>,
    metadata: BTreeMap<String, BTreeSet<String>>,
    environment: BTreeMap<String, BTreeSet<String>>,
    files: BTreeMap<String, BTreeSet<String>>,
    creations: BTreeMap<String, BTreeSet<(String, String)>>,
    tcp: BTreeMap<String, BTreeSet<std::net::SocketAddr>>,
    tcp_listen: BTreeMap<String, BTreeSet<std::net::SocketAddr>>,
    tcp_modules: BTreeMap<std::path::PathBuf, u64>,
    tcp_owners: BTreeMap<String, u64>,
    output_literals: BTreeMap<String, BTreeSet<(bool, String)>>,
}

impl RuntimeAuthority {
    pub(crate) fn grant(&mut self, symbol: &str, cap: Capability) {
        self.coarse.entry(symbol.to_owned()).or_default().insert(cap);
    }
    pub(crate) fn allows(&self, symbol: &str, cap: Capability) -> bool {
        self.coarse.get(symbol).is_some_and(|caps| caps.contains(cap))
    }
    pub(crate) fn grant_tcp_probe(&mut self, owner: &str, address: std::net::SocketAddr) {
        self.tcp.entry(owner.to_owned()).or_default().insert(address);
    }

    /// Assign a trusted process-local module ID, shared by its specialized
    /// functions. Neither the ID nor the endpoint is a SAL operand.
    pub(crate) fn bind_tcp_owner(&mut self, symbol: &str, module: &std::path::Path) {
        let next = self.tcp_modules.len() as u64 + 1;
        let id = *self.tcp_modules.entry(module.to_path_buf()).or_insert(next);
        self.tcp_owners.insert(symbol.to_owned(), id);
    }

    pub(crate) fn grant_tcp_listen(&mut self, symbol: &str, address: std::net::SocketAddr) {
        self.tcp_listen.entry(symbol.to_owned()).or_default().insert(address);
    }

    pub(crate) fn tcp_session_wrappers(&self) -> BTreeMap<String, (u8, u64, std::net::SocketAddr)> {
        let mut wrappers = BTreeMap::new();
        for (grants, operations) in [(&self.tcp, 0..4), (&self.tcp_listen, 4..10)] {
            for (symbol, addresses) in grants {
                let Some(&owner) = self.tcp_owners.get(symbol) else { continue };
                for address in addresses {
                    for op in operations.clone() {
                        wrappers.insert(tcp_session_symbol(op, owner, address), (op, owner, *address));
                    }
                }
            }
        }
        wrappers
    }

    fn allows_tcp_session_wrapper(&self, symbol: &str, wrapper: &str, arity: Option<usize>) -> bool {
        let Some(&owner) = self.tcp_owners.get(symbol) else { return false };
        [(&self.tcp, 0..4), (&self.tcp_listen, 4..10)].into_iter().any(|(grants, mut operations)| {
            grants.get(symbol).is_some_and(|addresses| addresses.iter().any(|address|
                operations.clone().any(|op| arity.is_none_or(|n| n == tcp_session_arity(op))
                    && tcp_session_symbol(op, owner, address) == wrapper)))
        })
    }

    pub(crate) fn tcp_wrappers(&self) -> BTreeMap<String, std::net::SocketAddr> {
        self.tcp.values().flatten().map(|address| (tcp_symbol(address), *address)).collect()
    }

    fn allows_tcp_wrapper(&self, owner: &str, symbol: &str) -> bool {
        self.tcp.get(owner).is_some_and(|addresses| addresses.iter().any(|a| tcp_symbol(a) == symbol))
    }

    pub(crate) fn grant_creation(&mut self, owner: &str, path: String, data: String) {
        self.creations.entry(owner.to_owned()).or_default().insert((path, data));
    }

    pub(crate) fn creation_wrappers(&self) -> BTreeMap<String, (String, String)> {
        self.creations.values().flatten().map(|(path, data)|
            (creation_symbol(path, data), (path.clone(), data.clone()))).collect()
    }

    fn allows_creation_wrapper(&self, owner: &str, symbol: &str) -> bool {
        self.creations.get(owner).is_some_and(|pairs| pairs.iter().any(|(path, data)|
            creation_symbol(path, data) == symbol))
    }

    pub(crate) fn grant_file(&mut self, owner: &str, path: String) {
        self.files.entry(owner.to_owned()).or_default().insert(path);
    }

    pub(crate) fn file_wrappers(&self) -> BTreeMap<String, (bool, String)> {
        self.files.values().flatten().flat_map(|path| [false, true].map(|byte|
            (file_symbol(byte, path), (byte, path.clone())))).collect()
    }

    fn allows_file_wrapper(&self, owner: &str, symbol: &str, arity: Option<usize>) -> bool {
        self.files.get(owner).is_some_and(|paths| paths.iter().any(|path|
            [false, true].into_iter().any(|byte| arity.is_none_or(|n| n == usize::from(byte))
                && file_symbol(byte, path) == symbol)))
    }

    pub(crate) fn grant_environment(&mut self, owner: &str, name: String) {
        self.environment.entry(owner.to_owned()).or_default().insert(name);
    }

    pub(crate) fn environment_wrappers(&self) -> BTreeMap<String, (bool, String)> {
        self.environment.values().flatten().flat_map(|name| [false, true].map(|byte|
            (environment_symbol(byte, name), (byte, name.clone())))).collect()
    }

    fn allows_environment_wrapper(&self, owner: &str, symbol: &str, arity: Option<usize>) -> bool {
        self.environment.get(owner).is_some_and(|names| names.iter().any(|name|
            [false, true].into_iter().any(|byte| arity.is_none_or(|n| n == usize::from(byte))
                && environment_symbol(byte, name) == symbol)))
    }

    pub(crate) fn grant_metadata(&mut self, symbol: &str, path: String) {
        self.metadata.entry(symbol.to_owned()).or_default().insert(path);
    }

    fn allows_metadata(&self, owner: &str, path: &str) -> bool {
        self.metadata.get(owner).is_some_and(|paths| paths.contains(path))
    }

    pub(crate) fn metadata_wrappers(&self) -> BTreeMap<String, String> {
        self.metadata.values().flatten().map(|path| (metadata_symbol(path), path.clone())).collect()
    }

    pub(crate) fn grant_output_literal(&mut self, owner: &str, stderr: bool, value: String) {
        self.output_literals.entry(owner.to_owned()).or_default().insert((stderr, value));
    }

    fn allows_output_literal(&self, owner: &str, stderr: bool, value: &str) -> bool {
        self.allows(owner, Capability::StdioWrite)
            && self.output_literals.get(owner).is_some_and(|items| items.contains(&(stderr, value.to_owned())))
    }

    pub(crate) fn output_wrappers(&self) -> BTreeMap<String, (bool, String)> {
        self.output_literals.values().flatten().map(|(stderr, value)|
            (output_symbol(*stderr, value), (*stderr, value.clone()))).collect()
    }

    pub(crate) fn needs(&self, cap: Capability) -> bool {
        self.coarse.values().any(|caps| caps.contains(cap))
    }
}

pub(crate) fn verify(ir: &IrModule, source_functions: &BTreeSet<&str>, authority: &RuntimeAuthority)
    -> Result<(), Vec<Diagnostic>>
{
    let mut errors = Vec::new();
    let mut seen = BTreeSet::new();
    // A source declaration is not proof that its implementation survived
    // lowering. Calls must resolve to an emitted, verified IR definition.
    let emitted: BTreeSet<&str> = ir.functions.iter()
        .map(|f| f.name.as_str())
        .filter(|name| source_functions.contains(name))
        .collect();
    if !ir.extern_fns.is_empty() || !ir.any_vtables.is_empty() {
        errors.push(denied("module", "native declarations or dynamic dispatch"));
    }
    let arities: BTreeMap<&str, usize> = ir.functions.iter()
        .map(|f| (f.name.as_str(), f.params.len())).collect();
    for f in &ir.functions {
        verify_user_call_arities(&f.name, &f.instructions, &arities, &mut errors);
        if !seen.insert(f.name.as_str()) || !source_functions.contains(f.name.as_str())
            || reserved_symbol(&f.name) {
            errors.push(denied(&f.name, "unknown, duplicate or reserved function identity"));
        }
        if !f.regions.is_empty() || !f.host_literals.is_empty() || !f.dim_params.is_empty() {
            errors.push(denied(&f.name, "tensor or device execution"));
        }
        verify_block(&f.name, &f.instructions, &emitted, authority, &mut errors);
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

pub(crate) fn tcp_session_arity(op: u8) -> usize {
    match op { 0 | 4 => 0, 1 | 6 => 2, 2 | 3 | 5 | 7 | 8 | 9 => 1, _ => usize::MAX }
}

fn tcp_session_symbol(op: u8, owner: u64, address: &std::net::SocketAddr) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update([op]);
    hash.update(owner.to_le_bytes());
    hash.update(address.to_string().as_bytes());
    format!("scs_session_{}", hex::encode(hash.finalize()))
}

fn tcp_symbol(address: &std::net::SocketAddr) -> String {
    use sha2::{Digest, Sha256};
    format!("scs_tcp_{}", hex::encode(Sha256::digest(address.to_string().as_bytes())))
}

fn creation_symbol(path: &str, data: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update((path.len() as u64).to_le_bytes());
    hash.update(path.as_bytes());
    hash.update(data.as_bytes());
    format!("scs_create_{}", hex::encode(hash.finalize()))
}

fn file_symbol(byte: bool, path: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update([u8::from(byte)]);
    hash.update(path.as_bytes());
    format!("scs_file_{}", hex::encode(hash.finalize()))
}

fn environment_symbol(byte: bool, name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update([u8::from(byte)]);
    hash.update(name.as_bytes());
    format!("scs_env_{}", hex::encode(hash.finalize()))
}

fn output_symbol(stderr: bool, value: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update([u8::from(stderr)]);
    hash.update(value.as_bytes());
    format!("scs_out_{}", hex::encode(hash.finalize()))
}

fn metadata_symbol(path: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("scs_meta_{}", hex::encode(Sha256::digest(path.as_bytes())))
}

/// Replace only a directly adjacent, uniquely consumed literal operand.
/// No string pointer survives into the verified scalar IR. Unknown forms
/// stay unchanged and are rejected by the ordinary IR allowlist.
pub(crate) fn lower_literal_metadata(ir: &mut IrModule, authority: &RuntimeAuthority) {
    for f in &mut ir.functions {
        let Ok(serialized) = serde_json::to_value(&f.instructions) else { continue };
        let mut occurrences = BTreeMap::new();
        count_strings(&serialized, &mut occurrences);
        for param in &f.params { *occurrences.entry(param.clone()).or_default() += 1; }
        lower_tcp_block(&f.name, &mut f.instructions, authority, &occurrences);
        lower_creation_block(&f.name, &mut f.instructions, authority, &occurrences);
        lower_environment_block(&f.name, &mut f.instructions, authority, &occurrences);
        lower_metadata_block(&f.name, &mut f.instructions, authority, &occurrences);
    }
}

fn count_strings(value: &serde_json::Value, counts: &mut BTreeMap<String, usize>) {
    match value {
        serde_json::Value::String(s) => *counts.entry(s.clone()).or_default() += 1,
        serde_json::Value::Array(a) => for v in a { count_strings(v, counts); },
        serde_json::Value::Object(o) => for v in o.values() { count_strings(v, counts); },
        _ => {}
    }
}

/// Remove a uniquely consumed environment-name literal in the same basic
/// block. The index remains a scalar; no string pointer reaches native code.
fn lower_tcp_block(owner: &str, body: &mut Vec<IrInst>, authority: &RuntimeAuthority,
    occurrences: &BTreeMap<String, usize>) {
    let mut i = 0;
    while i < body.len() {
        let replacement = if let IrInst::Call { dest, func, args } = &body[i] {
            let session_op = match func.as_str() {
                "sal_tcp_open" => Some(0), "sal_tcp_send_byte" => Some(1),
                "sal_tcp_recv_byte" => Some(2), "sal_tcp_close" => Some(3),
                "sal_tcp_listen" => Some(4), "sal_tcp_accept" => Some(5),
                "sal_tcp_server_send_byte" => Some(6), "sal_tcp_server_recv_byte" => Some(7),
                "sal_tcp_server_close" => Some(8), "sal_tcp_listener_close" => Some(9), _ => None,
            };
            let expected = session_op.map(|op| 2 + tcp_session_arity(op)).unwrap_or(2);
            if (func == "sal_tcp_probe" || session_op.is_some()) && args.len() == expected
                && args[0] != args[1] && args[..2].iter().all(|arg| occurrences.get(arg) == Some(&2)) {
                let host = body[..i].iter().enumerate().find_map(|(j, inst)| match inst {
                    IrInst::ConstString { dest, value } if dest == &args[0] => Some((j, value.as_str())),
                    _ => None,
                });
                let port = body[..i].iter().enumerate().find_map(|(j, inst)| match inst {
                    IrInst::ConstInt { dest, value } if dest == &args[1] => Some((j, *value)),
                    _ => None,
                });
                match (host, port) {
                    (Some((h, host)), Some((p, port))) => {
                        let server = session_op.is_some_and(|op| op >= 4);
                        let capability = if server { Capability::NetListen } else { Capability::NetConnect };
                        let grants = if server { &authority.tcp_listen } else { &authority.tcp };
                        u16::try_from(port).ok().and_then(|port|
                            crate::security_scopes::ScopedCapability::endpoint(capability, host, port).ok())
                            .and_then(|request| request.literal_socket_address())
                            .filter(|address| grants.get(owner).is_some_and(|allowed| allowed.contains(address)))
                            .and_then(|address| {
                                let wrapper = match session_op {
                                    Some(op) => tcp_session_symbol(op, *authority.tcp_owners.get(owner)?, &address),
                                    None => tcp_symbol(&address),
                                };
                                Some((h.min(p), h.max(p), IrInst::Call { dest: dest.clone(),
                                    func: wrapper, args: args[2..].to_vec() }))
                            })
                    }
                    _ => None,
                }
            } else { None }
        } else { None };
        if let Some((first, second, call)) = replacement {
            body[i] = call;
            body.remove(second);
            body.remove(first);
            i -= 1;
            continue;
        }
        match &mut body[i] {
            IrInst::If { then_body, else_body, .. } => {
                lower_tcp_block(owner, then_body, authority, occurrences);
                lower_tcp_block(owner, else_body, authority, occurrences);
            }
            IrInst::While { cond_insts, body, .. } => {
                lower_tcp_block(owner, cond_insts, authority, occurrences);
                lower_tcp_block(owner, body, authority, occurrences);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { lower_tcp_block(owner, &mut arm.body, authority, occurrences); }
                lower_tcp_block(owner, default_body, authority, occurrences);
            }
            _ => {}
        }
        i += 1;
    }
}

fn lower_creation_block(owner: &str, body: &mut Vec<IrInst>, authority: &RuntimeAuthority,
    occurrences: &BTreeMap<String, usize>) {
    let mut i = 0;
    while i < body.len() {
        let replacement = if let IrInst::Call { dest, func, args } = &body[i] {
            if func == "sal_file_create" && args.len() == 2 && args[0] != args[1]
                && args.iter().all(|arg| occurrences.get(arg) == Some(&2)) {
                let literal = |arg: &str| body[..i].iter().enumerate().find_map(|(j, inst)| {
                    match inst {
                        IrInst::ConstString { dest, value } if dest == arg => Some((j, value.as_str())),
                        _ => None,
                    }
                });
                match (literal(&args[0]), literal(&args[1])) {
                    (Some((p, path)), Some((d, data))) if authority.creations.get(owner)
                        .is_some_and(|pairs| pairs.contains(&(path.to_owned(), data.to_owned()))) =>
                        Some((p.min(d), p.max(d), IrInst::Call { dest: dest.clone(),
                            func: creation_symbol(path, data), args: vec![] })),
                    _ => None,
                }
            } else { None }
        } else { None };
        if let Some((first, second, call)) = replacement {
            body[i] = call;
            body.remove(second);
            body.remove(first);
            i -= 1;
            continue;
        }
        match &mut body[i] {
            IrInst::If { then_body, else_body, .. } => {
                lower_creation_block(owner, then_body, authority, occurrences);
                lower_creation_block(owner, else_body, authority, occurrences);
            }
            IrInst::While { cond_insts, body, .. } => {
                lower_creation_block(owner, cond_insts, authority, occurrences);
                lower_creation_block(owner, body, authority, occurrences);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { lower_creation_block(owner, &mut arm.body, authority, occurrences); }
                lower_creation_block(owner, default_body, authority, occurrences);
            }
            _ => {}
        }
        i += 1;
    }
}

fn lower_environment_block(owner: &str, body: &mut Vec<IrInst>, authority: &RuntimeAuthority,
    occurrences: &BTreeMap<String, usize>) {
    let mut i = 0;
    while i < body.len() {
        let replacement = if let IrInst::Call { dest, func, args } = &body[i] {
            let file = matches!(func.as_str(), "sal_file_len" | "sal_file_byte");
            let byte = matches!(func.as_str(), "sal_env_byte" | "sal_file_byte");
            let approved = if file { &authority.files } else { &authority.environment };
            if (file || byte || func == "sal_env_len") && args.len() == 1 + usize::from(byte)
                && occurrences.get(&args[0]) == Some(&2) {
                body[..i].iter().enumerate().rev().find_map(|(j, inst)| {
                    if let IrInst::ConstString { dest: literal, value } = inst {
                        if literal == &args[0] && approved.get(owner).is_some_and(|names| names.contains(value)) {
                            return Some((j, IrInst::Call { dest: dest.clone(),
                                func: if file { file_symbol(byte, value) } else { environment_symbol(byte, value) }, args: args[1..].to_vec() }));
                        }
                    }
                    None
                })
            } else { None }
        } else { None };
        if let Some((j, call)) = replacement {
            body[i] = call;
            body.remove(j);
            // The original following instruction is now at i.
            continue;
        }
        match &mut body[i] {
            IrInst::If { then_body, else_body, .. } => {
                lower_environment_block(owner, then_body, authority, occurrences);
                lower_environment_block(owner, else_body, authority, occurrences);
            }
            IrInst::While { cond_insts, body, .. } => {
                lower_environment_block(owner, cond_insts, authority, occurrences);
                lower_environment_block(owner, body, authority, occurrences);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { lower_environment_block(owner, &mut arm.body, authority, occurrences); }
                lower_environment_block(owner, default_body, authority, occurrences);
            }
            _ => {}
        }
        i += 1;
    }
}

fn lower_metadata_block(owner: &str, body: &mut Vec<IrInst>, authority: &RuntimeAuthority,
    occurrences: &BTreeMap<String, usize>) {
    let mut i = 0;
    while i < body.len() {
        let replacement = match (body.get(i), body.get(i + 1)) {
            (Some(IrInst::ConstString { dest: literal, value }),
             Some(IrInst::Call { dest, func, args }))
                if func == "sal_path_readable" && args.len() == 1 && args[0] == *literal
                && occurrences.get(literal) == Some(&2)
                && authority.allows_metadata(owner, value) =>
                    Some(IrInst::Call { dest: dest.clone(), func: metadata_symbol(value), args: vec![] }),
            (Some(IrInst::ConstString { dest: literal, value }),
             Some(IrInst::Call { dest, func, args }))
                if matches!(func.as_str(), "sal_print_str" | "sal_eprint_str")
                && args.len() == 1 && args[0] == *literal && occurrences.get(literal) == Some(&2)
                && authority.allows_output_literal(owner, func == "sal_eprint_str", value) =>
                    Some(IrInst::Call { dest: dest.clone(), func: output_symbol(func == "sal_eprint_str", value), args: vec![] }),
            _ => None,
        };
        if let Some(call) = replacement {
            body.splice(i..i + 2, [call]);
        } else {
            match &mut body[i] {
                IrInst::If { then_body, else_body, .. } => {
                    lower_metadata_block(owner, then_body, authority, occurrences);
                    lower_metadata_block(owner, else_body, authority, occurrences);
                }
                IrInst::While { cond_insts, body, .. } => {
                    lower_metadata_block(owner, cond_insts, authority, occurrences);
                    lower_metadata_block(owner, body, authority, occurrences);
                }
                IrInst::Switch { arms, default_body, .. } => {
                    for arm in arms { lower_metadata_block(owner, &mut arm.body, authority, occurrences); }
                    lower_metadata_block(owner, default_body, authority, occurrences);
                }
                _ => {}
            }
        }
        i += 1;
    }
}

/// Verify the call boundary once more on emitted LLVM. This is a conservative
/// check of compiler-generated textual LLVM, not a general LLVM parser or
/// a machine-code sandbox. Declarations alone do not grant call authority.
pub(crate) fn verify_llvm_calls(llvm: &str, source_functions: &BTreeSet<&str>,
    authority: &RuntimeAuthority) -> Result<(), Vec<Diagnostic>> {
    let mut errors = Vec::new();
    let mut owner: Option<String> = None;
    let mut definitions = BTreeSet::new();
    for line in llvm.lines().map(str::trim) {
        if line.starts_with("define ") {
            let name = line.split_once('@').and_then(|(_, tail)| tail.split_once('(')).map(|(n, _)| n);
            owner = name.map(|n| n.strip_prefix("sal_u_").unwrap_or(n).to_owned());
            let canonical = owner.as_deref().zip(name).is_some_and(|(n, raw)|
                source_functions.contains(n) && !reserved_symbol(n)
                    && (if n == "main" { raw == "main" } else { raw.starts_with("sal_u_") }));
            if !canonical || !owner.as_deref().is_some_and(|n| definitions.insert(n.to_owned())) {
                errors.push(denied("LLVM", "unrecognized or duplicate function definition"));
            }
            continue;
        }
        if line == "}" { owner = None; continue; }
        let Some(symbol) = owner.as_deref() else { continue };
        let instruction = line.split_once(" = ").map(|(_, v)| v).unwrap_or(line);
        let mut words = instruction.split_whitespace();
        let first = words.next().unwrap_or("");
        let opcode = if matches!(first, "tail" | "musttail" | "notail") {
            words.next().unwrap_or("")
        } else { first };
        if matches!(opcode, "invoke" | "callbr" | "indirectbr") {
            errors.push(denied(symbol, "indirect native control flow"));
            continue;
        }
        if opcode != "call" { continue; }
        // The first @ may occur in an argument of an indirect call. Only
        // accept the direct callee token immediately before the argument list.
        let target = instruction.split_once('(').and_then(|(head, _)| {
            let token = head.split_whitespace().last()?;
            let name = token.strip_prefix('@')?;
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'
        let Some(target) = target else {
            errors.push(denied(symbol, "indirect or unrecognized LLVM call"));
            continue;
        };
        let allowed = match target {
            "sal_runtime_init" => symbol == "main",
            "sal_now_ns" => authority.allows(symbol, Capability::Clock),
            "sal_print_i64" => authority.allows(symbol, Capability::StdioWrite),
            name if name.starts_with("sal_u_scs_session_") =>
                authority.allows_tcp_session_wrapper(symbol, name.strip_prefix("sal_u_").unwrap(), None),
            name if name.starts_with("sal_u_scs_tcp_") =>
                authority.allows_tcp_wrapper(symbol, name.strip_prefix("sal_u_").unwrap()),
            name if name.starts_with("sal_u_scs_create_") =>
                authority.allows_creation_wrapper(symbol, name.strip_prefix("sal_u_").unwrap()),
            name if name.starts_with("sal_u_scs_file_") =>
                authority.allows_file_wrapper(symbol, name.strip_prefix("sal_u_").unwrap(), None),
            name if name.starts_with("sal_u_scs_env_") =>
                authority.allows_environment_wrapper(symbol, name.strip_prefix("sal_u_").unwrap(), None),
            name if name.starts_with("sal_u_scs_meta_") => {
                let name = name.strip_prefix("sal_u_").unwrap();
                authority.metadata.get(symbol).is_some_and(|paths|
                    paths.iter().any(|path| metadata_symbol(path) == name))
            }
            name if name.starts_with("sal_u_scs_out_") => {
                let name = name.strip_prefix("sal_u_").unwrap();
                authority.allows(symbol, Capability::StdioWrite)
                    && authority.output_literals.get(symbol).is_some_and(|items|
                        items.iter().any(|(stderr, value)| output_symbol(*stderr, value) == name))
            }
            name if name.starts_with("sal_u_") => {
                let name = name.strip_prefix("sal_u_").unwrap();
                source_functions.contains(name) && !reserved_symbol(name)
            }
            _ => false,
        };
        if !allowed { errors.push(denied(symbol, &format!("LLVM call to {target}"))); }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

fn reserved_symbol(name: &str) -> bool {
    name.starts_with("scs_session_") || name.starts_with("scs_tcp_") || name.starts_with("scs_create_") || name.starts_with("scs_file_") || name.starts_with("scs_env_") || name.starts_with("scs_out_") || name.starts_with("scs_meta_") || name.starts_with("sal_") || name.starts_with("llvm.") || name.starts_with("__")
        || matches!(name, "_start" | "_init" | "_fini")
}

fn denied(owner: &str, operation: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::EEffect,
        format!("{owner}: restricted IR denies {operation}"), Default::default())
}

fn verify_user_call_arities(owner: &str, body: &[IrInst], arities: &BTreeMap<&str, usize>,
    errors: &mut Vec<Diagnostic>) {
    for inst in body {
        match inst {
            IrInst::Call { func, args, .. } if !reserved_symbol(func) => {
                if arities.get(func.as_str()).is_some_and(|n| *n != args.len()) {
                    errors.push(denied(owner, &format!("incorrect call arity for {func}")));
                }
            }
            IrInst::If { then_body, else_body, .. } => {
                verify_user_call_arities(owner, then_body, arities, errors);
                verify_user_call_arities(owner, else_body, arities, errors);
            }
            IrInst::While { cond_insts, body, .. } => {
                verify_user_call_arities(owner, cond_insts, arities, errors);
                verify_user_call_arities(owner, body, arities, errors);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { verify_user_call_arities(owner, &arm.body, arities, errors); }
                verify_user_call_arities(owner, default_body, arities, errors);
            }
            _ => {}
        }
    }
}

fn verify_block(owner: &str, instructions: &[IrInst], source_functions: &BTreeSet<&str>,
    authority: &RuntimeAuthority, errors: &mut Vec<Diagnostic>)
{
    for instruction in instructions {
        match instruction {
            IrInst::ConstInt { .. } | IrInst::ConstFloat { .. } | IrInst::Return { .. } => {}
            IrInst::Binary { op, .. } if matches!(op.as_str(),
                "+" | "-" | "*" | "/" | "%" | "==" | "!=" | "<" | "<=" | ">" | ">=" |
                "&&" | "||" | "&" | "|" | "^" | "<<" | ">>") => {}
            IrInst::Call { func, args, .. } if func == "sal_now_ns"
                && args.is_empty() && authority.allows(owner, Capability::Clock) => {}
            IrInst::Call { func, args, .. } if func == "sal_print_i64"
                && args.len() == 1 && authority.allows(owner, Capability::StdioWrite) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_session_")
                && authority.allows_tcp_session_wrapper(owner, func, Some(args.len())) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_tcp_")
                && args.is_empty() && authority.allows_tcp_wrapper(owner, func) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_create_")
                && args.is_empty() && authority.allows_creation_wrapper(owner, func) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_file_")
                && authority.allows_file_wrapper(owner, func, Some(args.len())) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_env_")
                && authority.allows_environment_wrapper(owner, func, Some(args.len())) => {}
            IrInst::Call { func, args, .. } if args.is_empty() && func.starts_with("scs_meta_")
                && authority.metadata.get(owner).is_some_and(|paths|
                    paths.iter().any(|path| metadata_symbol(path) == *func)) => {}
            IrInst::Call { func, args, .. } if args.is_empty() && func.starts_with("scs_out_")
                && authority.allows(owner, Capability::StdioWrite)
                && authority.output_literals.get(owner).is_some_and(|items|
                    items.iter().any(|(stderr, value)| output_symbol(*stderr, value) == *func)) => {}
            IrInst::Call { func, .. } if source_functions.contains(func.as_str())
                && !reserved_symbol(func)
                && !crate::infer::is_runtime_builtin(func)
                && crate::security_intrinsics::known_builtin_capabilities(func).is_none() => {}
            IrInst::Call { func, .. } => errors.push(denied(owner, &format!("call to {func}"))),
            IrInst::If { then_body, else_body, .. } => {
                verify_block(owner, then_body, source_functions, authority, errors);
                verify_block(owner, else_body, source_functions, authority, errors);
            }
            IrInst::While { cond_insts, body, .. } => {
                verify_block(owner, cond_insts, source_functions, authority, errors);
                verify_block(owner, body, source_functions, authority, errors);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { verify_block(owner, &arm.body, source_functions, authority, errors); }
                verify_block(owner, default_body, source_functions, authority, errors);
            }
            // New IR variants must be reviewed before admission.
            _ => errors.push(denied(owner, "unclassified instruction")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tcp_sessions_are_bound_to_lexical_module_endpoint_and_operation() {
        use std::path::Path;
        let mut authority = RuntimeAuthority::default();
        let address = "127.0.0.1:8080".parse().unwrap();
        for (symbol, module) in [("open", "app.sal"), ("send", "app.sal"), ("foreign", "lib.sal")] {
            authority.grant_tcp_probe(symbol, address);
            authority.bind_tcp_owner(symbol, Path::new(module));
        }
        let owner = authority.tcp_owners["open"];
        assert_eq!(owner, authority.tcp_owners["send"]);
        assert_ne!(owner, authority.tcp_owners["foreign"]);
        let send = tcp_session_symbol(1, owner, &address);
        assert!(authority.allows_tcp_session_wrapper("send", &send, Some(2)));
        assert!(!authority.allows_tcp_session_wrapper("foreign", &send, Some(2)));
        assert!(!authority.allows_tcp_session_wrapper("send", &send, Some(1)));
        assert!(!authority.allows_tcp_session_wrapper("send",
            &tcp_session_symbol(1, owner, &"127.0.0.1:8081".parse().unwrap()), Some(2)));
        let mut body = vec![
            IrInst::ConstString { dest: "t1".into(), value: "127.0.0.1".into() },
            IrInst::ConstInt { dest: "t2".into(), value: 8080 },
            IrInst::Call { dest: Some("t3".into()), func: "sal_tcp_send_byte".into(),
                args: vec!["t1".into(), "t2".into(), "handle".into(), "byte".into()] },
        ];
        lower_tcp_block("send", &mut body, &authority, &BTreeMap::from([("t1".into(), 2), ("t2".into(), 2)]));
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }]
            if func == &send && args == &vec!["handle".to_owned(), "byte".to_owned()]));
    }

    #[test]
    fn tcp_probe_requires_exact_owner_ip_and_port() {
        let mut authority = RuntimeAuthority::default();
        let address: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
        authority.grant_tcp_probe("client", address);
        let make = |host: &str, port: i64| vec![
            IrInst::ConstString { dest: "t1".into(), value: host.into() },
            IrInst::ConstInt { dest: "t2".into(), value: port },
            IrInst::Call { dest: Some("t3".into()), func: "sal_tcp_probe".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2), ("t2".into(), 2)]);
        for (owner, host, port) in [
            ("foreign", "127.0.0.1", 8080), ("client", "127.0.0.1", 8081),
            ("client", "127.0.0.2", 8080), ("client", "localhost", 8080),
            ("client", "::ffff:127.0.0.1", 8080), ("client", "127.0.0.1", 65536),
        ] {
            let mut body = make(host, port);
            lower_tcp_block(owner, &mut body, &authority, &counts);
            assert_eq!(body, make(host, port));
        }
        let mut body = make("127.0.0.1", 8080);
        lower_tcp_block("client", &mut body, &authority, &counts);
        let symbol = tcp_symbol(&address);
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }] if func == &symbol && args.is_empty()));
        assert!(authority.allows_tcp_wrapper("client", &symbol));
        assert!(!authority.allows_tcp_wrapper("foreign", &symbol));
    }

    #[test]
    fn exclusive_creation_requires_owner_path_and_payload_pair() {
        let mut authority = RuntimeAuthority::default();
        authority.grant_creation("writer", "/data/new".into(), "approved".into());
        authority.grant_file("reader", "/data/new".into());
        let make = |path: &str, data: &str| vec![
            IrInst::ConstString { dest: "t1".into(), value: path.into() },
            IrInst::ConstString { dest: "t2".into(), value: data.into() },
            IrInst::Call { dest: Some("t3".into()), func: "sal_file_create".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2), ("t2".into(), 2)]);
        for (owner, path, data) in [
            ("reader", "/data/new", "approved"), ("writer", "/data/other", "approved"),
            ("writer", "/data/new", "changed"),
        ] {
            let mut body = make(path, data);
            lower_creation_block(owner, &mut body, &authority, &counts);
            assert_eq!(body, make(path, data));
        }
        let mut body = make("/data/new", "approved");
        lower_creation_block("writer", &mut body, &authority, &counts);
        let symbol = creation_symbol("/data/new", "approved");
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }] if func == &symbol && args.is_empty()));
        assert!(authority.allows_creation_wrapper("writer", &symbol));
        assert!(!authority.allows_creation_wrapper("reader", &symbol));
        assert_ne!(creation_symbol("/a", "bc"), creation_symbol("/ab", "c"));
    }
    #[test]
    fn file_projection_does_not_inherit_metadata_or_environment_authority() {
        let mut authority = RuntimeAuthority::default();
        authority.grant_file("reader", "/data/a".into());
        authority.grant_metadata("metadata", "/data/a".into());
        authority.grant_environment("environment", "/data/a".into());
        let make = || vec![
            IrInst::ConstString { dest: "t1".into(), value: "/data/a".into() },
            IrInst::ConstInt { dest: "t2".into(), value: 0 },
            IrInst::Call { dest: Some("t3".into()), func: "sal_file_byte".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2)]);
        for owner in ["metadata", "environment", "other"] {
            let mut body = make();
            lower_environment_block(owner, &mut body, &authority, &counts);
            assert_eq!(body, make());
        }
        let mut body = make();
        lower_environment_block("reader", &mut body, &authority, &counts);
        let symbol = file_symbol(true, "/data/a");
        assert_eq!(body.len(), 2);
        assert!(authority.allows_file_wrapper("reader", &symbol, Some(1)));
        assert!(!authority.allows_file_wrapper("reader", &symbol, Some(0)));
        assert!(!authority.allows_file_wrapper("metadata", &symbol, Some(1)));
        assert!(!authority.allows_file_wrapper("reader", &file_symbol(true, "/data/b"), Some(1)));
    }
    #[test]
    fn environment_wrapper_is_bound_to_owner_name_and_arity() {
        let mut authority = RuntimeAuthority::default();
        authority.grant_environment("main", "TOKEN".into());
        let mut body = vec![
            IrInst::ConstString { dest: "t1".into(), value: "TOKEN".into() },
            IrInst::ConstInt { dest: "t2".into(), value: 1 },
            IrInst::Call { dest: Some("t3".into()), func: "sal_env_byte".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2)]);
        let mut foreign = body.clone();
        lower_environment_block("library", &mut foreign, &authority, &counts);
        assert_eq!(foreign, body);
        lower_environment_block("main", &mut body, &authority, &counts);
        assert_eq!(body.len(), 2);
        let symbol = environment_symbol(true, "TOKEN");
        assert!(matches!(&body[1], IrInst::Call { func, args, .. } if func == &symbol && args == &vec!["t2".to_owned()]));
        assert!(authority.allows_environment_wrapper("main", &symbol, Some(1)));
        assert!(!authority.allows_environment_wrapper("main", &symbol, Some(0)));
        assert!(!authority.allows_environment_wrapper("library", &symbol, Some(1)));
        assert!(!authority.allows_environment_wrapper("main", &environment_symbol(true, "OTHER"), Some(1)));
    }
    #[test]
    fn llvm_gate_checks_owner_after_emission() {
        let known = BTreeSet::from(["main", "library"]);
        let mut authority = RuntimeAuthority::default();
        authority.grant("main", Capability::Clock);
        let good = "define i64 @main() {\n %t = call i64 @sal_now_ns()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(good, &known, &authority).is_ok());
        let bad = "define i64 @sal_u_library() {\n %t = tail call i64 @sal_now_ns()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(bad, &known, &authority).is_err());
        let indirect = "define i64 @main() {\n %t = call i64 %ptr()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(indirect, &known, &authority).is_err());
        let native = "define i64 @main() {\n %t = call i64 @sal_read_file()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(native, &known, &authority).is_err());
    }
    #[test]
    fn literal_output_is_bound_to_owner_stream_and_exact_bytes() {
        let mut authority = RuntimeAuthority::default();
        authority.grant("main", Capability::StdioWrite);
        authority.grant_output_literal("main", false, "hello\n".into());
        let make = |func: &str, value: &str| vec![
            IrInst::ConstString { dest: "t1".into(), value: value.into() },
            IrInst::Call { dest: Some("t2".into()), func: func.into(), args: vec!["t1".into()] },
        ];
        let counts = BTreeMap::from([("t1".to_owned(), 2)]);
        let mut body = make("sal_print_str", "hello\n");
        lower_metadata_block("main", &mut body, &authority, &counts);
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }]
            if func == &output_symbol(false, "hello\n") && args.is_empty()));
        let mut errors = Vec::new();
        verify_block("main", &body, &BTreeSet::from(["main"]), &authority, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &BTreeSet::from(["library"]), &authority, &mut errors);
        assert_eq!(errors.len(), 1);
        for (func, value) in [("sal_eprint_str", "hello\n"), ("sal_print_str", "changed")] {
            let mut body = make(func, value);
            lower_metadata_block("main", &mut body, &authority, &counts);
            assert_eq!(body.len(), 2);
        }
    }
    #[test]
    fn metadata_rewrite_is_literal_and_owner_specific() {
        let mut allowed = RuntimeAuthority::default();
        allowed.grant_metadata("main", "/data/a".into());
        let make = || vec![
            IrInst::ConstString { dest: "t1".into(), value: "/data/a".into() },
            IrInst::Call { dest: Some("t2".into()), func: "sal_path_readable".into(), args: vec!["t1".into()] },
        ];
        let counts = BTreeMap::from([("t1".to_owned(), 2)]);
        let mut body = make();
        lower_metadata_block("main", &mut body, &allowed, &counts);
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }] if func == &metadata_symbol("/data/a") && args.is_empty()));
        let mut errors = Vec::new();
        verify_block("main", &body, &BTreeSet::from(["main"]), &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &BTreeSet::from(["library"]), &allowed, &mut errors);
        assert_eq!(errors.len(), 1);
        let mut body = make();
        lower_metadata_block("library", &mut body, &allowed, &counts);
        assert_eq!(body.len(), 2);
        lower_metadata_block("main", &mut body, &allowed, &BTreeMap::from([("t1".into(), 3)]));
        assert_eq!(body.len(), 2);
    }
    #[test]
    fn clock_permission_belongs_to_defining_function() {
        let functions = BTreeSet::from(["main", "library"]);
        let mut allowed = RuntimeAuthority::default();
        allowed.grant("main", Capability::Clock);
        let body = [IrInst::Call { dest: Some("t".into()), func: "sal_now_ns".into(), args: vec![] }];
        let mut errors = Vec::new();
        verify_block("main", &body, &functions, &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &functions, &allowed, &mut errors);
        assert_eq!(errors.len(), 1);
        let invalid = [IrInst::Call { dest: Some("t".into()), func: "sal_now_ns".into(), args: vec!["x".into()] }];
        verify_block("main", &invalid, &functions, &allowed, &mut errors);
        assert_eq!(errors.len(), 2);
    }
    #[test]
    fn integer_output_does_not_authorize_pointer_output_or_other_modules() {
        let known = BTreeSet::from(["main", "library"]);
        let mut allowed = RuntimeAuthority::default();
        allowed.grant("main", Capability::StdioWrite);
        let mut errors = Vec::new();
        let body = [IrInst::Call { dest: None, func: "sal_print_i64".into(), args: vec!["x".into()] }];
        verify_block("main", &body, &known, &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &known, &allowed, &mut errors);
        for func in ["sal_print", "sal_print_str", "sal_eprint_str"] {
            verify_block("main", &[IrInst::Call { dest: None, func: func.into(), args: vec!["x".into()] }],
                &known, &allowed, &mut errors);
        }
        assert_eq!(errors.len(), 4);
    }
    #[test]
    fn rejects_native_call_hidden_in_nested_control_flow() {
        let known = BTreeSet::from(["main", "helper"]);
        let mut errors = Vec::new();
        let body = vec![IrInst::While {
            cond_insts: vec![], cond: "c".into(), carried: vec![],
            body: vec![IrInst::Call { dest: None, func: "sal_read_file".into(), args: vec![] }],
        }];
        verify_block("main", &body, &known, &RuntimeAuthority::default(), &mut errors);
        assert!(errors.iter().any(|e| e.message.contains("sal_read_file")));
    }
    #[test]
    fn accepts_scalar_and_known_direct_call() {
        let known = BTreeSet::from(["main", "helper"]);
        let mut errors = Vec::new();
        verify_block("main", &[
            IrInst::ConstInt { dest: "v".into(), value: 42 },
            IrInst::Call { dest: Some("r".into()), func: "helper".into(), args: vec!["v".into()] },
            IrInst::Return { value: "r".into() },
        ], &known, &RuntimeAuthority::default(), &mut errors);
        assert!(errors.is_empty());
    }
    #[test]
    fn rejects_entry_and_internal_symbols_as_user_calls() {
        for name in ["_start", "_init", "__stack_chk_fail", "llvm.trap"] {
            let mut errors = Vec::new();
            verify_block("main", &[IrInst::Call { dest: None, func: name.into(), args: vec![] }],
                &BTreeSet::from([name]), &RuntimeAuthority::default(), &mut errors);
            assert!(!errors.is_empty(), "{name}");
        }
    }
    #[test]
    fn rejects_reserved_symbol_even_if_present_in_source() {
        let mut errors = Vec::new();
        verify_block("main", &[IrInst::Call { dest: None, func: "sal_syscall".into(), args: vec![] }],
            &BTreeSet::from(["sal_syscall"]), &RuntimeAuthority::default(), &mut errors);
        assert!(!errors.is_empty());
    }
}
 | b'-')) {
                return None;
            }
            Some(name)
        });
        let Some(target) = target else {
            errors.push(denied(symbol, "indirect or unrecognized LLVM call"));
            continue;
        };
        let allowed = match target {
            "sal_runtime_init" => symbol == "main",
            "sal_now_ns" => authority.allows(symbol, Capability::Clock),
            "sal_print_i64" => authority.allows(symbol, Capability::StdioWrite),
            name if name.starts_with("sal_u_scs_session_") =>
                authority.allows_tcp_session_wrapper(symbol, name.strip_prefix("sal_u_").unwrap(), None),
            name if name.starts_with("sal_u_scs_tcp_") =>
                authority.allows_tcp_wrapper(symbol, name.strip_prefix("sal_u_").unwrap()),
            name if name.starts_with("sal_u_scs_create_") =>
                authority.allows_creation_wrapper(symbol, name.strip_prefix("sal_u_").unwrap()),
            name if name.starts_with("sal_u_scs_file_") =>
                authority.allows_file_wrapper(symbol, name.strip_prefix("sal_u_").unwrap(), None),
            name if name.starts_with("sal_u_scs_env_") =>
                authority.allows_environment_wrapper(symbol, name.strip_prefix("sal_u_").unwrap(), None),
            name if name.starts_with("sal_u_scs_meta_") => {
                let name = name.strip_prefix("sal_u_").unwrap();
                authority.metadata.get(symbol).is_some_and(|paths|
                    paths.iter().any(|path| metadata_symbol(path) == name))
            }
            name if name.starts_with("sal_u_scs_out_") => {
                let name = name.strip_prefix("sal_u_").unwrap();
                authority.allows(symbol, Capability::StdioWrite)
                    && authority.output_literals.get(symbol).is_some_and(|items|
                        items.iter().any(|(stderr, value)| output_symbol(*stderr, value) == name))
            }
            name if name.starts_with("sal_u_") => {
                let name = name.strip_prefix("sal_u_").unwrap();
                source_functions.contains(name) && !reserved_symbol(name)
            }
            _ => false,
        };
        if !allowed { errors.push(denied(symbol, &format!("LLVM call to {target}"))); }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

fn reserved_symbol(name: &str) -> bool {
    name.starts_with("scs_session_") || name.starts_with("scs_tcp_") || name.starts_with("scs_create_") || name.starts_with("scs_file_") || name.starts_with("scs_env_") || name.starts_with("scs_out_") || name.starts_with("scs_meta_") || name.starts_with("sal_") || name.starts_with("llvm.") || name.starts_with("__")
        || matches!(name, "_start" | "_init" | "_fini")
}

fn denied(owner: &str, operation: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::EEffect,
        format!("{owner}: restricted IR denies {operation}"), Default::default())
}

fn verify_block(owner: &str, instructions: &[IrInst], source_functions: &BTreeSet<&str>,
    authority: &RuntimeAuthority, errors: &mut Vec<Diagnostic>)
{
    for instruction in instructions {
        match instruction {
            IrInst::ConstInt { .. } | IrInst::ConstFloat { .. } | IrInst::Return { .. } => {}
            IrInst::Binary { op, .. } if matches!(op.as_str(),
                "+" | "-" | "*" | "/" | "%" | "==" | "!=" | "<" | "<=" | ">" | ">=" |
                "&&" | "||" | "&" | "|" | "^" | "<<" | ">>") => {}
            IrInst::Call { func, args, .. } if func == "sal_now_ns"
                && args.is_empty() && authority.allows(owner, Capability::Clock) => {}
            IrInst::Call { func, args, .. } if func == "sal_print_i64"
                && args.len() == 1 && authority.allows(owner, Capability::StdioWrite) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_session_")
                && authority.allows_tcp_session_wrapper(owner, func, Some(args.len())) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_tcp_")
                && args.is_empty() && authority.allows_tcp_wrapper(owner, func) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_create_")
                && args.is_empty() && authority.allows_creation_wrapper(owner, func) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_file_")
                && authority.allows_file_wrapper(owner, func, Some(args.len())) => {}
            IrInst::Call { func, args, .. } if func.starts_with("scs_env_")
                && authority.allows_environment_wrapper(owner, func, Some(args.len())) => {}
            IrInst::Call { func, args, .. } if args.is_empty() && func.starts_with("scs_meta_")
                && authority.metadata.get(owner).is_some_and(|paths|
                    paths.iter().any(|path| metadata_symbol(path) == *func)) => {}
            IrInst::Call { func, args, .. } if args.is_empty() && func.starts_with("scs_out_")
                && authority.allows(owner, Capability::StdioWrite)
                && authority.output_literals.get(owner).is_some_and(|items|
                    items.iter().any(|(stderr, value)| output_symbol(*stderr, value) == *func)) => {}
            IrInst::Call { func, .. } if source_functions.contains(func.as_str())
                && !reserved_symbol(func)
                && !crate::infer::is_runtime_builtin(func)
                && crate::security_intrinsics::known_builtin_capabilities(func).is_none() => {}
            IrInst::Call { func, .. } => errors.push(denied(owner, &format!("call to {func}"))),
            IrInst::If { then_body, else_body, .. } => {
                verify_block(owner, then_body, source_functions, authority, errors);
                verify_block(owner, else_body, source_functions, authority, errors);
            }
            IrInst::While { cond_insts, body, .. } => {
                verify_block(owner, cond_insts, source_functions, authority, errors);
                verify_block(owner, body, source_functions, authority, errors);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { verify_block(owner, &arm.body, source_functions, authority, errors); }
                verify_block(owner, default_body, source_functions, authority, errors);
            }
            // New IR variants must be reviewed before admission.
            _ => errors.push(denied(owner, "unclassified instruction")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tcp_sessions_are_bound_to_lexical_module_endpoint_and_operation() {
        use std::path::Path;
        let mut authority = RuntimeAuthority::default();
        let address = "127.0.0.1:8080".parse().unwrap();
        for (symbol, module) in [("open", "app.sal"), ("send", "app.sal"), ("foreign", "lib.sal")] {
            authority.grant_tcp_probe(symbol, address);
            authority.bind_tcp_owner(symbol, Path::new(module));
        }
        let owner = authority.tcp_owners["open"];
        assert_eq!(owner, authority.tcp_owners["send"]);
        assert_ne!(owner, authority.tcp_owners["foreign"]);
        let send = tcp_session_symbol(1, owner, &address);
        assert!(authority.allows_tcp_session_wrapper("send", &send, Some(2)));
        assert!(!authority.allows_tcp_session_wrapper("foreign", &send, Some(2)));
        assert!(!authority.allows_tcp_session_wrapper("send", &send, Some(1)));
        assert!(!authority.allows_tcp_session_wrapper("send",
            &tcp_session_symbol(1, owner, &"127.0.0.1:8081".parse().unwrap()), Some(2)));
        let mut body = vec![
            IrInst::ConstString { dest: "t1".into(), value: "127.0.0.1".into() },
            IrInst::ConstInt { dest: "t2".into(), value: 8080 },
            IrInst::Call { dest: Some("t3".into()), func: "sal_tcp_send_byte".into(),
                args: vec!["t1".into(), "t2".into(), "handle".into(), "byte".into()] },
        ];
        lower_tcp_block("send", &mut body, &authority, &BTreeMap::from([("t1".into(), 2), ("t2".into(), 2)]));
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }]
            if func == &send && args == &vec!["handle".to_owned(), "byte".to_owned()]));
    }

    #[test]
    fn tcp_probe_requires_exact_owner_ip_and_port() {
        let mut authority = RuntimeAuthority::default();
        let address: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
        authority.grant_tcp_probe("client", address);
        let make = |host: &str, port: i64| vec![
            IrInst::ConstString { dest: "t1".into(), value: host.into() },
            IrInst::ConstInt { dest: "t2".into(), value: port },
            IrInst::Call { dest: Some("t3".into()), func: "sal_tcp_probe".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2), ("t2".into(), 2)]);
        for (owner, host, port) in [
            ("foreign", "127.0.0.1", 8080), ("client", "127.0.0.1", 8081),
            ("client", "127.0.0.2", 8080), ("client", "localhost", 8080),
            ("client", "::ffff:127.0.0.1", 8080), ("client", "127.0.0.1", 65536),
        ] {
            let mut body = make(host, port);
            lower_tcp_block(owner, &mut body, &authority, &counts);
            assert_eq!(body, make(host, port));
        }
        let mut body = make("127.0.0.1", 8080);
        lower_tcp_block("client", &mut body, &authority, &counts);
        let symbol = tcp_symbol(&address);
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }] if func == &symbol && args.is_empty()));
        assert!(authority.allows_tcp_wrapper("client", &symbol));
        assert!(!authority.allows_tcp_wrapper("foreign", &symbol));
    }

    #[test]
    fn exclusive_creation_requires_owner_path_and_payload_pair() {
        let mut authority = RuntimeAuthority::default();
        authority.grant_creation("writer", "/data/new".into(), "approved".into());
        authority.grant_file("reader", "/data/new".into());
        let make = |path: &str, data: &str| vec![
            IrInst::ConstString { dest: "t1".into(), value: path.into() },
            IrInst::ConstString { dest: "t2".into(), value: data.into() },
            IrInst::Call { dest: Some("t3".into()), func: "sal_file_create".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2), ("t2".into(), 2)]);
        for (owner, path, data) in [
            ("reader", "/data/new", "approved"), ("writer", "/data/other", "approved"),
            ("writer", "/data/new", "changed"),
        ] {
            let mut body = make(path, data);
            lower_creation_block(owner, &mut body, &authority, &counts);
            assert_eq!(body, make(path, data));
        }
        let mut body = make("/data/new", "approved");
        lower_creation_block("writer", &mut body, &authority, &counts);
        let symbol = creation_symbol("/data/new", "approved");
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }] if func == &symbol && args.is_empty()));
        assert!(authority.allows_creation_wrapper("writer", &symbol));
        assert!(!authority.allows_creation_wrapper("reader", &symbol));
        assert_ne!(creation_symbol("/a", "bc"), creation_symbol("/ab", "c"));
    }
    #[test]
    fn file_projection_does_not_inherit_metadata_or_environment_authority() {
        let mut authority = RuntimeAuthority::default();
        authority.grant_file("reader", "/data/a".into());
        authority.grant_metadata("metadata", "/data/a".into());
        authority.grant_environment("environment", "/data/a".into());
        let make = || vec![
            IrInst::ConstString { dest: "t1".into(), value: "/data/a".into() },
            IrInst::ConstInt { dest: "t2".into(), value: 0 },
            IrInst::Call { dest: Some("t3".into()), func: "sal_file_byte".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2)]);
        for owner in ["metadata", "environment", "other"] {
            let mut body = make();
            lower_environment_block(owner, &mut body, &authority, &counts);
            assert_eq!(body, make());
        }
        let mut body = make();
        lower_environment_block("reader", &mut body, &authority, &counts);
        let symbol = file_symbol(true, "/data/a");
        assert_eq!(body.len(), 2);
        assert!(authority.allows_file_wrapper("reader", &symbol, Some(1)));
        assert!(!authority.allows_file_wrapper("reader", &symbol, Some(0)));
        assert!(!authority.allows_file_wrapper("metadata", &symbol, Some(1)));
        assert!(!authority.allows_file_wrapper("reader", &file_symbol(true, "/data/b"), Some(1)));
    }
    #[test]
    fn environment_wrapper_is_bound_to_owner_name_and_arity() {
        let mut authority = RuntimeAuthority::default();
        authority.grant_environment("main", "TOKEN".into());
        let mut body = vec![
            IrInst::ConstString { dest: "t1".into(), value: "TOKEN".into() },
            IrInst::ConstInt { dest: "t2".into(), value: 1 },
            IrInst::Call { dest: Some("t3".into()), func: "sal_env_byte".into(), args: vec!["t1".into(), "t2".into()] },
        ];
        let counts = BTreeMap::from([("t1".into(), 2)]);
        let mut foreign = body.clone();
        lower_environment_block("library", &mut foreign, &authority, &counts);
        assert_eq!(foreign, body);
        lower_environment_block("main", &mut body, &authority, &counts);
        assert_eq!(body.len(), 2);
        let symbol = environment_symbol(true, "TOKEN");
        assert!(matches!(&body[1], IrInst::Call { func, args, .. } if func == &symbol && args == &vec!["t2".to_owned()]));
        assert!(authority.allows_environment_wrapper("main", &symbol, Some(1)));
        assert!(!authority.allows_environment_wrapper("main", &symbol, Some(0)));
        assert!(!authority.allows_environment_wrapper("library", &symbol, Some(1)));
        assert!(!authority.allows_environment_wrapper("main", &environment_symbol(true, "OTHER"), Some(1)));
    }
    #[test]
    fn llvm_gate_checks_owner_after_emission() {
        let known = BTreeSet::from(["main", "library"]);
        let mut authority = RuntimeAuthority::default();
        authority.grant("main", Capability::Clock);
        let good = "define i64 @main() {\n %t = call i64 @sal_now_ns()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(good, &known, &authority).is_ok());
        let bad = "define i64 @sal_u_library() {\n %t = tail call i64 @sal_now_ns()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(bad, &known, &authority).is_err());
        let indirect = "define i64 @main() {\n %t = call i64 %ptr()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(indirect, &known, &authority).is_err());
        let native = "define i64 @main() {\n %t = call i64 @sal_read_file()\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(native, &known, &authority).is_err());
    }
    #[test]
    fn literal_output_is_bound_to_owner_stream_and_exact_bytes() {
        let mut authority = RuntimeAuthority::default();
        authority.grant("main", Capability::StdioWrite);
        authority.grant_output_literal("main", false, "hello\n".into());
        let make = |func: &str, value: &str| vec![
            IrInst::ConstString { dest: "t1".into(), value: value.into() },
            IrInst::Call { dest: Some("t2".into()), func: func.into(), args: vec!["t1".into()] },
        ];
        let counts = BTreeMap::from([("t1".to_owned(), 2)]);
        let mut body = make("sal_print_str", "hello\n");
        lower_metadata_block("main", &mut body, &authority, &counts);
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }]
            if func == &output_symbol(false, "hello\n") && args.is_empty()));
        let mut errors = Vec::new();
        verify_block("main", &body, &BTreeSet::from(["main"]), &authority, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &BTreeSet::from(["library"]), &authority, &mut errors);
        assert_eq!(errors.len(), 1);
        for (func, value) in [("sal_eprint_str", "hello\n"), ("sal_print_str", "changed")] {
            let mut body = make(func, value);
            lower_metadata_block("main", &mut body, &authority, &counts);
            assert_eq!(body.len(), 2);
        }
    }
    #[test]
    fn metadata_rewrite_is_literal_and_owner_specific() {
        let mut allowed = RuntimeAuthority::default();
        allowed.grant_metadata("main", "/data/a".into());
        let make = || vec![
            IrInst::ConstString { dest: "t1".into(), value: "/data/a".into() },
            IrInst::Call { dest: Some("t2".into()), func: "sal_path_readable".into(), args: vec!["t1".into()] },
        ];
        let counts = BTreeMap::from([("t1".to_owned(), 2)]);
        let mut body = make();
        lower_metadata_block("main", &mut body, &allowed, &counts);
        assert!(matches!(&body[..], [IrInst::Call { func, args, .. }] if func == &metadata_symbol("/data/a") && args.is_empty()));
        let mut errors = Vec::new();
        verify_block("main", &body, &BTreeSet::from(["main"]), &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &BTreeSet::from(["library"]), &allowed, &mut errors);
        assert_eq!(errors.len(), 1);
        let mut body = make();
        lower_metadata_block("library", &mut body, &allowed, &counts);
        assert_eq!(body.len(), 2);
        lower_metadata_block("main", &mut body, &allowed, &BTreeMap::from([("t1".into(), 3)]));
        assert_eq!(body.len(), 2);
    }
    #[test]
    fn clock_permission_belongs_to_defining_function() {
        let functions = BTreeSet::from(["main", "library"]);
        let mut allowed = RuntimeAuthority::default();
        allowed.grant("main", Capability::Clock);
        let body = [IrInst::Call { dest: Some("t".into()), func: "sal_now_ns".into(), args: vec![] }];
        let mut errors = Vec::new();
        verify_block("main", &body, &functions, &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &functions, &allowed, &mut errors);
        assert_eq!(errors.len(), 1);
        let invalid = [IrInst::Call { dest: Some("t".into()), func: "sal_now_ns".into(), args: vec!["x".into()] }];
        verify_block("main", &invalid, &functions, &allowed, &mut errors);
        assert_eq!(errors.len(), 2);
    }
    #[test]
    fn integer_output_does_not_authorize_pointer_output_or_other_modules() {
        let known = BTreeSet::from(["main", "library"]);
        let mut allowed = RuntimeAuthority::default();
        allowed.grant("main", Capability::StdioWrite);
        let mut errors = Vec::new();
        let body = [IrInst::Call { dest: None, func: "sal_print_i64".into(), args: vec!["x".into()] }];
        verify_block("main", &body, &known, &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &known, &allowed, &mut errors);
        for func in ["sal_print", "sal_print_str", "sal_eprint_str"] {
            verify_block("main", &[IrInst::Call { dest: None, func: func.into(), args: vec!["x".into()] }],
                &known, &allowed, &mut errors);
        }
        assert_eq!(errors.len(), 4);
    }
    #[test]
    fn rejects_native_call_hidden_in_nested_control_flow() {
        let known = BTreeSet::from(["main", "helper"]);
        let mut errors = Vec::new();
        let body = vec![IrInst::While {
            cond_insts: vec![], cond: "c".into(), carried: vec![],
            body: vec![IrInst::Call { dest: None, func: "sal_read_file".into(), args: vec![] }],
        }];
        verify_block("main", &body, &known, &RuntimeAuthority::default(), &mut errors);
        assert!(errors.iter().any(|e| e.message.contains("sal_read_file")));
    }
    #[test]
    fn accepts_scalar_and_known_direct_call() {
        let known = BTreeSet::from(["main", "helper"]);
        let mut errors = Vec::new();
        verify_block("main", &[
            IrInst::ConstInt { dest: "v".into(), value: 42 },
            IrInst::Call { dest: Some("r".into()), func: "helper".into(), args: vec!["v".into()] },
            IrInst::Return { value: "r".into() },
        ], &known, &RuntimeAuthority::default(), &mut errors);
        assert!(errors.is_empty());
    }
    #[test]
    fn rejects_entry_and_internal_symbols_as_user_calls() {
        for name in ["_start", "_init", "__stack_chk_fail", "llvm.trap"] {
            let mut errors = Vec::new();
            verify_block("main", &[IrInst::Call { dest: None, func: name.into(), args: vec![] }],
                &BTreeSet::from([name]), &RuntimeAuthority::default(), &mut errors);
            assert!(!errors.is_empty(), "{name}");
        }
    }
    #[test]
    fn rejects_reserved_symbol_even_if_present_in_source() {
        let mut errors = Vec::new();
        verify_block("main", &[IrInst::Call { dest: None, func: "sal_syscall".into(), args: vec![] }],
            &BTreeSet::from(["sal_syscall"]), &RuntimeAuthority::default(), &mut errors);
        assert!(!errors.is_empty());
    }
}

#[cfg(test)]
mod llvm_indirect_tests {
    use super::*;
    #[test]
    fn indirect_call_cannot_borrow_a_symbol_from_its_arguments() {
        let known = BTreeSet::from(["main", "helper"]);
        let authority = RuntimeAuthority::default();
        for call in [
            "call i64 %ptr(ptr @sal_u_helper)",
            "call i64 asm sideeffect \"\", \"\"()",
            "call i64 bitcast (ptr @sal_u_helper to ptr)()",
        ] {
            let llvm = format!("define i64 @main() {{\n %t = {call}\n ret i64 %t\n}}\n");
            assert!(verify_llvm_calls(&llvm, &known, &authority).is_err(), "{call}");
        }
        let direct = "define i64 @main() {\n %t = call i64 @sal_u_helper(i64 1)\n ret i64 %t\n}\n";
        assert!(verify_llvm_calls(direct, &known, &authority).is_ok());
    }
}


#[cfg(test)]
mod emitted_definition_tests {
    use super::*;
    use crate::ir::IrFunction;
    fn function(name: &str, instructions: Vec<IrInst>) -> IrFunction {
        IrFunction { name: name.into(), params: vec![], instructions,
            regions: vec![], dim_params: vec![], host_literals: vec![] }
    }
    #[test]
    fn source_name_without_emitted_body_is_not_a_valid_call_target() {
        let known = BTreeSet::from(["main", "helper"]);
        let authority = RuntimeAuthority::default();
        let mut ir = IrModule { functions: vec![function("main", vec![
            IrInst::Call { dest: Some("r".into()), func: "helper".into(), args: vec![] },
            IrInst::Return { value: "r".into() },
        ])], extern_fns: vec![], any_vtables: vec![] };
        assert!(verify(&ir, &known, &authority).is_err());
        ir.functions.push(function("helper", vec![
            IrInst::ConstInt { dest: "v".into(), value: 0 },
            IrInst::Return { value: "v".into() },
        ]));
        assert!(verify(&ir, &known, &authority).is_ok());
        ir.functions.push(ir.functions[1].clone());
        assert!(verify(&ir, &known, &authority).is_err());
    }
    #[test]
    fn dynamic_protocol_dispatch_is_not_a_scalar_direct_call() {
        let mut errors = Vec::new();
        verify_block("main", &[IrInst::AnyCall {
            dest: Some("r".into()), receiver: "object".into(), slot: 0, args: vec![],
        }], &BTreeSet::from(["main"]), &RuntimeAuthority::default(), &mut errors);
        assert_eq!(errors.len(), 1);
    }
}

#[cfg(test)]
mod llvm_definition_tests {
    use super::*;
    #[test]
    fn definitions_cannot_alias_an_authorized_lexical_owner() {
        let known = BTreeSet::from(["main", "helper"]);
        let authority = RuntimeAuthority::default();
        for name in ["helper", "sal_u_main", "unknown", "sal_u_unknown"] {
            let llvm = format!("define i64 @{name}() {{\n ret i64 0\n}}\n");
            assert!(verify_llvm_calls(&llvm, &known, &authority).is_err(), "{name}");
        }
        let good = "define i64 @sal_u_helper() {\n ret i64 0\n}\n";
        assert!(verify_llvm_calls(good, &known, &authority).is_ok());
        assert!(verify_llvm_calls(&format!("{good}{good}"), &known, &authority).is_err());
    }
}

#[cfg(test)]
mod arity_tests {
    use super::*;
    #[test]
    fn rejects_wrong_user_call_arity_inside_loop() {
        let arities = BTreeMap::from([("helper", 1)]);
        let mut errors = Vec::new();
        let body = [IrInst::While {
            cond_insts: vec![], cond: "c".into(), carried: vec![],
            body: vec![IrInst::Call { dest: None, func: "helper".into(), args: vec![] }],
        }];
        verify_user_call_arities("main", &body, &arities, &mut errors);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("incorrect call arity"));
    }
}
