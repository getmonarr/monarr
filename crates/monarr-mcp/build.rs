#[path = "operations_build.rs"]
mod operations_build;
mod settings_build;

fn main() {
    operations_build::generate();
    settings_build::generate();
}
