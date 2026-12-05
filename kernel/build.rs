use std::fmt::Write;

/// Vectors for which the CPU pushes an error code.
const HAS_ERROR_CODE: &[u32] = &[8, 10, 11, 12, 13, 14, 17, 21, 29, 30];

/// Generates one entry stub per interrupt vector plus a table of their
/// addresses. Each stub normalizes the stack to [vector, error code, CPU
/// frame] and jumps to the common entry in `arch::x86_64::interrupts`.
fn isr_stubs() -> String {
    let mut s = String::from(".section .text.isr_stubs, \"ax\"\n");
    for v in 0..256u32 {
        writeln!(s, ".balign 16\nisr_stub_{v}:").unwrap();
        if !HAS_ERROR_CODE.contains(&v) {
            s.push_str("    push 0\n");
        }
        writeln!(s, "    push {v}\n    jmp isr_common").unwrap();
    }
    s.push_str(".section .rodata.isr_stub_table, \"a\"\n.balign 8\n.global isr_stub_table\nisr_stub_table:\n");
    for v in 0..256u32 {
        writeln!(s, "    .quad isr_stub_{v}").unwrap();
    }
    s
}

/// Embeds the C userland built by `cargo xtask userland` (empty slices when
/// it has not been built, e.g. for clippy).
fn user_blobs(dir: &str, out: &str) {
    let user = format!("{dir}/../target/user");
    let mut s = String::from("pub static BLOBS: &[(&str, &[u8])] = &[\n");
    for name in ["hello", "shell", "usertest"] {
        let path = format!("{user}/{name}.elf");
        println!("cargo:rerun-if-changed={path}");
        if std::path::Path::new(&path).exists() {
            writeln!(s, "    ({name:?}, include_bytes!({path:?})),").unwrap();
        } else {
            writeln!(s, "    ({name:?}, &[]),").unwrap();
        }
    }
    s.push_str("];\n");
    std::fs::write(format!("{out}/user_blobs.rs"), s).unwrap();
}

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/isr_stubs.s"), isr_stubs()).unwrap();
    user_blobs(&dir, &out);
    println!("cargo:rustc-link-arg-bins=-T{dir}/linker.ld");
    println!("cargo:rustc-link-arg-bins=-zmax-page-size=0x1000");
    println!("cargo:rustc-link-arg-bins=--no-dynamic-linker");
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=build.rs");
}
