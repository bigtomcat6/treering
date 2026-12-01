fn main() {
    std::process::exit(treering_core::askpass::client::run(std::env::args_os().skip(1)));
}
