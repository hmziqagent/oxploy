use std::collections::HashSet;
use std::time::Duration;

use oxploy_infra::server::ServerContext;
use serde_yaml::Value;

use crate::deploy::{append_log, run_docker_args};

const SETTLE: Duration = Duration::from_secs(10);

pub(crate) fn policy_exempt_services(yaml: &str) -> HashSet<String> {
    let mut exempt = HashSet::new();
    let Ok(mut document) = serde_yaml::from_str::<Value>(yaml) else {
        return exempt;
    };
    if document.apply_merge().is_err() {
        return exempt;
    }
    let Some(services) = document.get("services").and_then(Value::as_mapping) else {
        return exempt;
    };
    for (name, service) in services {
        let Some(name) = name.as_str() else { continue };
        if service.get("restart").is_some()
            || service.get("deploy").and_then(|deploy| deploy.get("restart_policy")).is_some()
        {
            exempt.insert(name.to_owned());
        }
        let Some(depends_on) = service.get("depends_on").and_then(Value::as_mapping) else {
            continue;
        };
        for (dependency, condition) in depends_on {
            if condition.get("condition").and_then(Value::as_str)
                == Some("service_completed_successfully")
                && let Some(dependency) = dependency.as_str()
            {
                exempt.insert(dependency.to_owned());
            }
        }
    }
    exempt
}

fn lacks_policy(
    policy: Option<&str>,
    running: bool,
    service: &str,
    exempt: &HashSet<String>,
) -> bool {
    running && matches!(policy, None | Some("" | "no")) && !exempt.contains(service)
}

async fn without_policy(
    server: &ServerContext,
    project: &str,
    exempt: &HashSet<String>,
) -> Vec<String> {
    let label = format!("com.docker.compose.project={project}");
    let Ok(containers) = server.docker().list_containers_by_label(&label).await else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for container in containers {
        let Some(id) = container.id else { continue };
        let service = container
            .labels
            .as_ref()
            .and_then(|labels| labels.get("com.docker.compose.service"))
            .cloned()
            .unwrap_or_default();
        let Ok(info) = server.docker().inspect_container(&id).await else { continue };
        let running = info.state.and_then(|state| state.running).unwrap_or(false);
        let policy = info
            .host_config
            .and_then(|host| host.restart_policy)
            .and_then(|policy| policy.name)
            .map(|name| name.to_string());
        if lacks_policy(policy.as_deref(), running, &service, exempt) {
            found.push(id);
        }
    }
    found
}

pub(crate) async fn keep_compose_services_running(
    server: &ServerContext,
    project: &str,
    yaml: &str,
    log_path: &str,
) {
    let exempt = policy_exempt_services(yaml);
    if without_policy(server, project, &exempt).await.is_empty() {
        return;
    }
    tokio::time::sleep(SETTLE).await;
    let ids = without_policy(server, project, &exempt).await;
    if ids.is_empty() {
        return;
    }
    let mut args = vec!["update".to_owned(), "--restart".to_owned(), "unless-stopped".to_owned()];
    args.extend(ids);
    if let Err(error) = run_docker_args(server, &args, None, log_path).await {
        append_log(
            &Some(log_path.to_owned()),
            &format!("Could not set a restart policy on the running services: {error}"),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_policies_and_one_off_dependencies_are_left_alone() {
        let exempt = policy_exempt_services(
            "services:\n  web:\n    image: a\n    depends_on:\n      migrate:\n        condition: service_completed_successfully\n  migrate:\n    image: a\n  once:\n    image: a\n    restart: \"no\"\n  swarm:\n    image: a\n    deploy:\n      restart_policy:\n        condition: none\n",
        );
        assert!(!exempt.contains("web"));
        for name in ["migrate", "once", "swarm"] {
            assert!(exempt.contains(name), "{name}");
        }
        assert!(lacks_policy(Some("no"), true, "web", &exempt));
        assert!(!lacks_policy(Some("always"), true, "web", &exempt));
        assert!(!lacks_policy(Some("no"), false, "web", &exempt));
        assert!(!lacks_policy(Some("no"), true, "migrate", &exempt));
    }
}
