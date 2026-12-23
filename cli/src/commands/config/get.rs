use crate::{config::Config as CliConfig, error::WKCliError};

use super::ConfigName;

pub fn handle_get(config_name: &ConfigName) -> Result<bool, WKCliError> {
    let config = CliConfig::load_from_default_path()?;
    println!("{:?}", config_name);
    match config_name {
        ConfigName::WukongApiUrl => println!("{}", config.core.wukong_api_url),
    };
    Ok(true)
}
