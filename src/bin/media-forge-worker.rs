//! The isolation worker: serves one decode request on stdin and stdout
//! under operating-system limits. Started by `media_forge` itself; set the
//! config's `worker_program` to this program's path.

fn main() {
    std::process::exit(media_forge::worker::main());
}
