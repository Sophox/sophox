use clap::Parser;
use osm2rdf::{Args, Command, parser, update};

fn main() -> anyhow::Result<()> {
    let env = env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "osm2rdf=info");
    env_logger::Builder::from_env(env).init();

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
