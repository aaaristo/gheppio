//! Where Gheppio runs. The `rondine` command builds this program and asks it.
//!
//! Accounts are yours, so they come from the environment and not from the source:
//! `GHEPPIO_AWS_ACCOUNT=.. GHEPPIO_AWS_REGION=.. GHEPPIO_AWS_PROFILE=.. rondine preview aws`
//! `GHEPPIO_CLOUDFLARE_ACCOUNT=.. rondine preview cloudflare`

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
    let mut all = Environments::new().env("dev", Env::new().target(local::target())).default_env("dev");
    if let (Some(account), Some(region)) = (var("GHEPPIO_AWS_ACCOUNT"), var("GHEPPIO_AWS_REGION")) {
        let mut target = aws::target("aws").account(&account).region(&region).keep_logs(30.days());
        if let Some(profile) = var("GHEPPIO_AWS_PROFILE") {
            target = target.profile(&profile);
        }
        all = all.env("aws", cloud(target));
    }
    if let Some(account) = var("GHEPPIO_CLOUDFLARE_ACCOUNT") {
        all = all.env("cloudflare", cloud(cloudflare::target("cloudflare").account(&account)));
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_cloud_deployment_is_private() {
        let d = rondine_deploy::describe(&gheppio::app(), &environments(|name| Some(if name.ends_with("ACCOUNT") { "123456789012" } else { "eu-west-1" }.into())));
        assert_eq!(d.errors, Vec::<String>::new());
        let mut names = vec![];
        for e in &d.environments {
            let local = e.targets.iter().all(|t| matches!(t, Target::Local(_)));
            assert!(e.private || local, "`{}` is open to everyone", e.name);
            names.push(e.name.as_str());
        }
        assert_eq!(names, ["dev", "aws", "cloudflare"]);
    }
}
