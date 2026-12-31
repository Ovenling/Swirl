include!("../../packaging/windows/resources.rs");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    compile_resources("swirl")
}
