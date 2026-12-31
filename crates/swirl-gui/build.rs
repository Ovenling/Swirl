include!("../../packaging/windows/resources.rs");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    compile_resources("swirld")?;
    compile_resources("swirl-editor")?;
    compile_resources("swirl_gui")
}
