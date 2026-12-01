//! Build script: compiles the Ring VM shim C file used by the Bolt framework.

fn main() {
    let ring_home = std::env::var("RING").expect("RING env var must point at the Ring tree");
    let include = std::path::Path::new(&ring_home).join("language/include");
    let include_src = std::path::Path::new(&ring_home).join("language/src/include");
    let mut build = cc::Build::new();
    build.file("shim/bolt_vm_shim.c").warnings(false);
    if include.exists() {
        build.include(&include);
    }
    if include_src.exists() {
        build.include(&include_src);
    }
    build.compile("bolt_vm_shim");
    println!("cargo:rerun-if-changed=shim/bolt_vm_shim.c");
    println!("cargo:rerun-if-env-changed=RING");
}
