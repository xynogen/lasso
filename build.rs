fn main() -> Result<(), slint_build::CompileError> {
    use std::{collections::HashMap, path::PathBuf};
    println!("cargo:rerun-if-env-changed=SLINT_COMPILER_DENY_WARNINGS");
    let libraries = HashMap::from([("lucide".into(), PathBuf::from(lucide_slint::lib()))]);
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_library_paths(libraries),
    )
}
