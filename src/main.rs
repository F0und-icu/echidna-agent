fn main() {
    if let Err(error) = echidna::run(std::env::args_os()) {
        if !matches!(error, echidna::CliError::ChatReported(_)) {
            eprintln!("{error}");
        }
        std::process::exit(1);
    }
}
