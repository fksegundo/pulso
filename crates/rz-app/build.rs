fn main() {
    if let Err(e) = slint_build::compile("ui/app.slint") {
        eprintln!("falha ao compilar app.slint: {e}");
        std::process::exit(1);
    }
}
