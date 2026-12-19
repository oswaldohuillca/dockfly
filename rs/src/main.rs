use dockfly::config;

fn main() {
    match config::Config::from_env() {
        Ok(cfg) => println!("{cfg:?}"),
        Err(e) => {
            eprintln!("dockfly: {e:#}");
            std::process::exit(1);
        }
    }
}
