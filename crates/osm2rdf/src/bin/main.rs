use clap::Parser;
use osm2rdf::{Args, Command, STDOUT, export, parser, update, wiki};

fn main() -> anyhow::Result<()> {
    let env = env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "osm2rdf=info");
    // Whatever RUST_LOG says, ureq logs no more than its info: at trace it dumps the bytes of requests, which have the
    // bearer token of the access to QLever
    env_logger::Builder::from_env(env)
        .filter_module("ureq", log::LevelFilter::Info)
        .filter_module("ureq_proto", log::LevelFilter::Info)
        .init();

    let args = Args::parse();
    match args.cmd {
        Command::Parse { ref output_dir, .. } => {
            // With the output `-`, stdout is the Turtle and nothing else may go there
            let to_stdout = output_dir.as_os_str() == STDOUT;
            let stats = parser::parse(args)?;
            if to_stdout {
                eprintln!("Run statistics:\n{stats:#?}");
            } else {
                println!("Run statistics:\n{stats:#?}");
            }
        }
        Command::InitState(args) => update::init_state(&args)?,
        Command::Update(args) => update::update(&args)?,
        Command::CatchUp(args) => update::catch_up(&args)?,
        Command::Wiki(args) => wiki::run(&args)?,
        Command::Export(args) => {
            // Stdout may be the Turtle
            let stats = export::export(&args)?;
            eprintln!("Run statistics:\n{stats:#?}");
        }
    }
    Ok(())
}
