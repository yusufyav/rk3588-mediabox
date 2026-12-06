fn main() {
    // slint-build refuses the interface's warnings when this is set
    // (scripts/cargo-no-warnings.sh) but does not ask cargo to rerun when it
    // changes; without this a cached build would never be checked again.
    println!("cargo:rerun-if-env-changed=SLINT_COMPILER_DENY_WARNINGS");
    // The interface's languages ("Kullanıcı Arayüzü Dili"): gettext
    // catalogues under ui/translations/<locale>/LC_MESSAGES/mediabox-tv.po,
    // bundled into the binary and chosen at run time
    // (`slint::select_bundled_translation`). The strings are written in
    // Turkish, the source language, which needs no catalogue.
    let config = slint_build::CompilerConfiguration::new().with_bundled_translations("ui/translations");
    slint_build::compile_with_config("ui/app.slint", config).expect("the interface did not compile");
    build_id();
}

/// The build "Yardım ve hakkında" names, as the reference names its own
/// (`process.env.COMMIT_HASH`, the first 13 characters): the commit this
/// interface was built from, with a "+" when its tree had changes that were
/// not in it. "—" outside a checkout.
fn build_id() {
    // The build image has the sources but not the checkout's git: the
    // script that runs it reads the build and hands it in.
    println!("cargo:rerun-if-env-changed=MEDIABOX_TV_BUILD");
    if let Some(id) = std::env::var("MEDIABOX_TV_BUILD").ok().filter(|id| !id.is_empty()) {
        println!("cargo:rustc-env=MEDIABOX_TV_BUILD={id}");
        return;
    }
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let id = match git(&["rev-parse", "HEAD"]) {
        Some(hash) if hash.len() >= 13 => {
            let changed = git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|out| !out.is_empty());
            format!("{}{}", &hash[..13], if changed { "+" } else { "" })
        }
        _ => "—".to_string(),
    };
    println!("cargo:rustc-env=MEDIABOX_TV_BUILD={id}");
    // Again when the commit or the tree changes; the interface's own sources
    // are what this crate's changes are, and the index moves with a commit.
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
        println!("cargo:rerun-if-changed={dir}/index");
    }
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=build.rs");
}
