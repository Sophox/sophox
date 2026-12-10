use clap::Parser;
use osm2rdf::{Args, Command, parser, update};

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
        Command::Parse { .. } => {
            let stats = parser::parse(args)?;
            println!("Run statistics:\n{stats:#?}");
        }
        Command::InitState(args) => update::init_state(&args)?,
        Command::Update(args) => update::update(&args)?,
    }
    Ok(())
}
