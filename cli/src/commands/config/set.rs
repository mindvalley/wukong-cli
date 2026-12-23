use crate::{config::Config as CliConfig, error::WKCliError};

use super::ConfigName;

pub fn handle_set(config_name: &ConfigName, config_value: &str) -> Result<bool, WKCliError> {
    let mut config = CliConfig::load_from_default_path()?;
    match config_name {
        ConfigName::WukongApiUrl => {
            config.core.wukong_api_url = config_value.trim().to_string();
            config.save_to_default_path()?;
            println!("Updated property [core/wukong_api_url].");
        }
    };
    Ok(true)
}
