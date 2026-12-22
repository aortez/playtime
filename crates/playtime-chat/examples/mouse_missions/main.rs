mod run;

#[derive(clap::Parser)]
#[command(about = "Run a scripted Mouse mission offline. No HTTP, hardware or model.")]
struct Args {
    #[arg(long, required = true)]
    mouse_sim: bool,
    #[arg(long)]
    out: Option<std::path::PathBuf>,
}

#[tokio::main]
async fn main() -> playtime_chat::Result<()> {
    let args = <Args as clap::Parser>::parse();
    let report = run::run(args.out.as_deref()).await?;
    for check in report["checks"].as_array().unwrap() {
        println!("PASS  {}", check[0].as_str().unwrap());
    }
    println!("{}/{} checks passed", report["passed"], report["total"]);
    Ok(())
}
