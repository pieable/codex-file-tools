mod batch;
mod codec;
mod extract;
mod flow;
mod fsroot;
mod git_read;
mod protocol;
mod query;
mod reader;
mod recall;
mod search;
mod stat;
mod writer;

fn main() -> std::process::ExitCode {
    match protocol::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("codex-files: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
