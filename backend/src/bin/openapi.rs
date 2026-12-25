fn main() -> anyhow::Result<()> {
    let api_prefix = backend::config::api_prefix_from_env()?;
    println!("{}", backend::api::openapi(&api_prefix).to_pretty_json()?);
    Ok(())
}
