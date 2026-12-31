//! Where Gheppio runs. The `rondine` command builds this program and asks it.
//!
//! Accounts are yours, so they come from the environment and not from the source:
//! `GHEPPIO_AWS_ACCOUNT=.. GHEPPIO_AWS_REGION=.. GHEPPIO_AWS_PROFILE=.. rondine preview aws`
//! `GHEPPIO_CLOUDFLARE_ACCOUNT=.. rondine preview cloudflare`
//!
//! `GHEPPIO_GROUP_MB` and `GHEPPIO_FAN_OUT` change how large indexes are searched (DESIGN.md, section 17).

use rondine_deploy::{aws, cloudflare, local, prelude::*};

fn main() {
    rondine_deploy::run(gheppio::app(), environments(|name| std::env::var(name).ok()))
}

/// Every deployment in a cloud starts here. Gheppio doesn't check who is calling (DESIGN.md, section 9),
/// so without `private` anyone could read and change all indexes.
fn cloud(target: impl Into<Target>) -> Env {
    Env::new().private().target(target)
}

fn environments(var: impl Fn(&str) -> Option<String>) -> Environments {
    // a Worker has less memory and computing time than a Lambda function
    let group_mb = |usual: &str| var("GHEPPIO_GROUP_MB").unwrap_or(usual.into());
    let fan_out = || var("GHEPPIO_FAN_OUT").unwrap_or("32".into());
    let mut all = Environments::new().env("dev", Env::new().target(local::target())).default_env("dev");
    if let (Some(account), Some(region)) = (var("GHEPPIO_AWS_ACCOUNT"), var("GHEPPIO_AWS_REGION")) {
        let mut target = aws::target("aws").account(&account).region(&region).keep_logs(30.days());
        target = target.var("GHEPPIO_GROUP_MB", &group_mb("300")).var("GHEPPIO_FAN_OUT", &fan_out());
        if let Some(profile) = var("GHEPPIO_AWS_PROFILE") {
            target = target.profile(&profile);
        }
        all = all.env("aws", cloud(target));
    }
    if let Some(account) = var("GHEPPIO_CLOUDFLARE_ACCOUNT") {
        let target = cloudflare::target("cloudflare").account(&account);
        all = all.env("cloudflare", cloud(target.var("GHEPPIO_GROUP_MB", &group_mb("32")).var("GHEPPIO_FAN_OUT", &fan_out())));
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_cloud_deployment_is_private() {
        let d = rondine_deploy::describe(&gheppio::app(), &environments(|name| Some(if name.ends_with("ACCOUNT") { "123456789012" } else if name.ends_with("REGION") { "eu-west-1" } else { "7" }.into())));
        assert_eq!(d.errors, Vec::<String>::new());
        let mut names = vec![];
        for e in &d.environments {
            let local = e.targets.iter().all(|t| matches!(t, Target::Local(_)));
            assert!(e.private || local, "`{}` is open to everyone", e.name);
            assert!(local || format!("{e:?}").contains(r#""GHEPPIO_GROUP_MB": "7""#), "`{}` ignores the setting", e.name);
            names.push(e.name.as_str());
        }
        assert_eq!(names, ["dev", "aws", "cloudflare"]);
    }
}
