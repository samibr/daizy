//! Makes the ad/tracker host list from the EasyList and EasyPrivacy files.
//!
//! Only simple whole-host rules are used: `||host^`. Rules with a path, a
//! wildcard or options are skipped, because this browser matches by host name
//! only. Exception rules (`@@||host^`) remove a host again.

use std::collections::BTreeSet;

fn main() {
    let mut block: BTreeSet<String> = BTreeSet::new();
    let mut allow: BTreeSet<String> = BTreeSet::new();

    for name in ["lists/easylist.txt", "lists/easyprivacy.txt"] {
        println!("cargo:rerun-if-changed={name}");
        let Ok(text) = std::fs::read_to_string(name) else { continue };
        for line in text.lines() {
            let line = line.trim();
            let (except, rest) = match line.strip_prefix("@@") {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let Some(rule) = rest.strip_prefix("||") else { continue };
            // The rule must end at the `^` separator: no path, no options.
            let Some(host) = rule.strip_suffix('^') else { continue };
            if host.is_empty()
                || !host.contains('.')
                || host.contains('*')
                || host.contains('/')
                || host.contains('|')
                || host.contains('^')
                || host.contains('$')
            {
                continue;
            }
            let host = host.to_ascii_lowercase();
            if except {
                allow.insert(host);
            } else {
                block.insert(host);
            }
        }
    }

    for host in &allow {
        block.remove(host);
    }

    let mut out = String::with_capacity(block.len() * 40);
    out.push_str("// Made by build.rs from lists/. Do not edit.\n");
    out.push_str("pub static BLOCK_HOSTS: &[&str] = &[\n");
    for host in &block {
        out.push_str("    \"");
        out.push_str(host);
        out.push_str("\",\n");
    }
    out.push_str("];\n");

    let path = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("block_hosts.rs");
    std::fs::write(path, out).expect("failed to write the host list");
}
