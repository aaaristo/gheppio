//! Where Gheppio runs. The `rondine` command builds this program and asks it.
//!
//! Accounts are yours, so they come from the environment and not from the source:
//! `GHEPPIO_AWS_ACCOUNT=.. GHEPPIO_AWS_REGION=.. GHEPPIO_AWS_PROFILE=.. rondine preview aws`
//! `GHEPPIO_CLOUDFLARE_ACCOUNT=.. rondine preview cloudflare`
//! `GHEPPIO_AZURE_TENANT=.. GHEPPIO_AZURE_SUBSCRIPTION=.. GHEPPIO_AZURE_REGION=.. rondine preview azure`
//! `GHEPPIO_GCP_PROJECT=.. GHEPPIO_GCP_REGION=.. rondine preview gcp`
//!
//! `GHEPPIO_GROUP_MB` and `GHEPPIO_FAN_OUT` change how large indexes are searched (DESIGN.md, section 17).

use rondine_deploy::{aws, azure, cloudflare, gcp, local, prelude::*};

fn main() {
    rondine_deploy::run(gheppio::app(), environments(|name| std::env::var(name).ok()))
}

/// Every deployment in a cloud starts here. Gheppio doesn't check who is calling (DESIGN.md, section 9),
/// so without `private` anyone could read and change all indexes.
fn cloud(target: impl Into<Target>) -> Env {
    Env::new().private().target(target)
}

/// On Azure and Google Cloud, requests share the memory of an instance, and one search can read up to 64 MB of an index
/// (to measure).
const MEMORY_MB: u32 = 2048;
const REQUESTS_PER_INSTANCE: u32 = 16;

fn environments(var: impl Fn(&str) -> Option<String>) -> Environments {
    // the app has defaults for what isn't set
    let settings = |env: Env| {
        let set = ["GHEPPIO_GROUP_MB", "GHEPPIO_FAN_OUT"].into_iter().filter_map(|name| Some((name, var(name)?)));
        set.fold(env, |env, (name, value)| env.var(name, &value))
    };
    let mut all = Environments::new().env("dev", Env::new().target(local::target())).default_env("dev");
    if let (Some(account), Some(region)) = (var("GHEPPIO_AWS_ACCOUNT"), var("GHEPPIO_AWS_REGION")) {
        let mut target = aws::target("aws").account(&account).region(&region).keep_logs(30.days());
        if let Some(profile) = var("GHEPPIO_AWS_PROFILE") {
            target = target.profile(&profile);
        }
        all = all.env("aws", settings(cloud(target)));
    }
    if let Some(account) = var("GHEPPIO_CLOUDFLARE_ACCOUNT") {
        all = all.env("cloudflare", settings(cloud(cloudflare::target("cloudflare").account(&account))));
    }
    if let (Some(tenant), Some(subscription), Some(region)) = (var("GHEPPIO_AZURE_TENANT"), var("GHEPPIO_AZURE_SUBSCRIPTION"), var("GHEPPIO_AZURE_REGION")) {
        let target = azure::target("azure").tenant(&tenant).subscription(&subscription).region(&region);
        all = all.env("azure", settings(cloud(target.memory_mb(MEMORY_MB).requests_per_instance(REQUESTS_PER_INSTANCE))));
    }
    if let (Some(project), Some(region)) = (var("GHEPPIO_GCP_PROJECT"), var("GHEPPIO_GCP_REGION")) {
        let target = gcp::target("gcp").project(&project).region(&region);
        all = all.env("gcp", settings(cloud(target.memory_mb(MEMORY_MB).requests_per_instance(REQUESTS_PER_INSTANCE))));
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(name: &str) -> Option<String> {
        let value = match name {
            "GHEPPIO_AWS_REGION" => "eu-west-1",
            "GHEPPIO_AZURE_REGION" => "westeurope",
            "GHEPPIO_GCP_REGION" => "europe-west1",
            "GHEPPIO_GCP_PROJECT" => "my-project",
            "GHEPPIO_AZURE_TENANT" | "GHEPPIO_AZURE_SUBSCRIPTION" => "00000000-0000-0000-0000-000000000001",
            "GHEPPIO_AWS_ACCOUNT" | "GHEPPIO_CLOUDFLARE_ACCOUNT" => "123456789012",
            _ => "7",
        };
        Some(value.into())
    }

    #[test]
    fn every_cloud_deployment_is_private() {
        let d = rondine_deploy::describe(&gheppio::app(), &environments(value));
        assert_eq!(d.errors, Vec::<String>::new());
        let mut names = vec![];
        for e in &d.environments {
            let local = e.targets.iter().all(|t| matches!(t, Target::Local(_)));
            assert!(e.private || local, "`{}` is open to everyone", e.name);
            assert!(local || format!("{e:?}").contains(r#""GHEPPIO_GROUP_MB": "7""#), "`{}` ignores the setting", e.name);
            names.push(e.name.as_str());
        }
        assert_eq!(names, ["dev", "aws", "cloudflare", "azure", "gcp"]);
    }

    /// Otherwise the defaults of the app would never apply.
    #[test]
    fn settings_are_only_passed_on_when_set() {
        let unset = |name: &str| if ["GHEPPIO_GROUP_MB", "GHEPPIO_FAN_OUT"].contains(&name) { None } else { value(name) };
        let d = rondine_deploy::describe(&gheppio::app(), &environments(unset));
        assert_eq!(d.errors, Vec::<String>::new());
        assert_eq!(d.environments.len(), 5);
        assert!(!format!("{:?}", d.environments).contains("GHEPPIO_"));
    }
}
