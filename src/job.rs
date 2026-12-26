use crate::backend::Job;
use serde_json::{Value, json};
use std::path::Path;

pub(crate) const CACHE_MOUNT_PATH: &str = "/var/cache/offload";

/// A Job name that Kubernetes accepts: lower-case alphanumerics and dashes, at most 63 characters.
pub fn job_name(repo: &str, id: &str) -> String {
    let max_repo = 40.min(63usize.saturating_sub("offload--".len() + id.len()));
    let repo: String = repo
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(max_repo)
        .collect();
    format!("offload-{}-{id}", repo.trim_matches('-'))
}

/// The Job for one command: a pod that sleeps while offload copies the worktree in and runs commands in it.
pub fn spec(job: &Job, cache_host_path: Option<&Path>) -> Value {
    let (p, r) = (job.placement, job.resources);
    let labels = json!({"app": "offload", "offload/run": job.run_id});
    let tolerations: Vec<Value> = p
        .tolerations
        .iter()
        .map(|t| {
            let mut v = json!({"key": t.key, "operator": if t.value.is_some() { "Equal" } else { "Exists" }});
            if let Some(value) = &t.value {
                v["value"] = json!(value);
            }
            if let Some(effect) = &t.effect {
                v["effect"] = json!(effect);
            }
            v
        })
        .collect();
    let mut node_affinity = json!({
        "requiredDuringSchedulingIgnoredDuringExecution": {
            "nodeSelectorTerms": [{"matchExpressions": [
                {"key": "kubernetes.io/arch", "operator": "In", "values": job.arch},
            ]}],
        },
    });
    let mut preferred = Vec::new();
    if !p.avoid_node_labels.is_empty() {
        let avoid: Vec<Value> =
            p.avoid_node_labels.iter().map(|k| json!({"key": k, "operator": "DoesNotExist"})).collect();
        preferred.push(json!({"weight": 100, "preference": {"matchExpressions": avoid}}));
    }
    let cache = cache_host_path.zip(job.cache.as_ref());
    if let Some((_, cache)) = cache
        && let Some(node) = cache.preferred_node
    {
        preferred.push(json!({
            "weight": 50,
            "preference": {"matchFields": [
                {"key": "metadata.name", "operator": "In", "values": [node]},
            ]},
        }));
    }
    if !preferred.is_empty() {
        node_affinity["preferredDuringSchedulingIgnoredDuringExecution"] = Value::Array(preferred);
    }
    let mut env = vec![
        json!({"name": "CARGO_BUILD_JOBS", "value": r.cargo_jobs.to_string()}),
        json!({"name": "OFFLOAD_WORKDIR", "value": job.workdir}),
    ];
    let mut container = json!({
        "name": "build",
        "image": job.image,
        "imagePullPolicy": "Always",
        "command": ["sleep", r.timeout.to_string()],
        "resources": {
            "requests": {"cpu": r.cpu.to_string(), "memory": r.memory, "ephemeral-storage": r.ephemeral_storage},
            "limits": {"memory": r.memory},
        },
    });
    let mut volumes = Vec::new();
    if let Some((host_path, cache)) = cache {
        let worktree_host_path = host_path.join(cache.key);
        env.push(json!({"name": "OFFLOAD_CACHE_DIR", "value": CACHE_MOUNT_PATH}));
        container["volumeMounts"] = json!([{"name": "offload-cache", "mountPath": CACHE_MOUNT_PATH}]);
        volumes.push(json!({
            "name": "offload-cache",
            "hostPath": {"path": worktree_host_path.to_string_lossy(), "type": "DirectoryOrCreate"},
        }));
    }
    container["env"] = Value::Array(env);
    let mut pod = json!({
        "restartPolicy": "Never",
        "automountServiceAccountToken": false,
        "nodeSelector": p.node_selector,
        "affinity": {"nodeAffinity": node_affinity},
        "tolerations": tolerations,
        "containers": [container],
    });
    if !volumes.is_empty() {
        pod["volumes"] = Value::Array(volumes);
        // The kubelet creates a missing hostPath directory as root 0755; the build runs as the image's user.
        pod["initContainers"] = json!([{
            "name": "cache-perms",
            "image": job.image,
            "imagePullPolicy": "Always",
            "command": ["chmod", "0777", CACHE_MOUNT_PATH],
            "securityContext": {"runAsUser": 0},
            "resources": {"requests": {"cpu": "10m", "memory": "16Mi"}, "limits": {"memory": "16Mi"}},
            "volumeMounts": [{"name": "offload-cache", "mountPath": CACHE_MOUNT_PATH}],
        }]);
    }
    if let Some(class) = &p.priority_class {
        pod["priorityClassName"] = json!(class);
    }
    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": job.name, "labels": labels},
        "spec": {
            "backoffLimit": 0,
            "activeDeadlineSeconds": r.timeout,
            "ttlSecondsAfterFinished": 0,
            "template": {"metadata": {"labels": labels}, "spec": pod},
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Placement, Resources, Toleration};
    use std::collections::BTreeMap;

    fn placement() -> Placement {
        Placement {
            node_selector: BTreeMap::from([("offload/build".into(), "true".into())]),
            tolerations: vec![Toleration {
                key: "offload/build".into(),
                value: Some("dedicated".into()),
                effect: Some("NoSchedule".into()),
            }],
            priority_class: Some("offload-build".into()),
            avoid_node_labels: vec![],
        }
    }

    fn resources() -> Resources {
        Resources {
            cpu: 1.0,
            memory: "6Gi".into(),
            memory_mib: 6144,
            ephemeral_storage: "10Gi".into(),
            cargo_jobs: 4,
            timeout: 3600,
        }
    }

    fn make(p: &Placement, r: &Resources) -> Value {
        let arch = ["amd64".to_string(), "arm64".to_string()];
        spec(
            &Job {
                name: "offload-widget-1234abcd",
                run_id: "1234abcd",
                image: "reg/base:main",
                workdir: "/home/runner/_work/widget/widget",
                arch: &arch,
                placement: p,
                resources: r,
                base: None,
                ports: &[],
                cache: None,
            },
            None,
        )
    }

    #[test]
    fn the_spec_carries_what_the_design_asks_for() {
        let s = make(&placement(), &resources());
        assert_eq!(s["metadata"]["name"], "offload-widget-1234abcd");
        assert_eq!(s["metadata"]["labels"]["app"], "offload");
        assert_eq!(s["metadata"]["labels"]["offload/run"], "1234abcd");
        assert_eq!(s["spec"]["backoffLimit"], 0);
        assert_eq!(s["spec"]["activeDeadlineSeconds"], 3600);
        assert_eq!(s["spec"]["ttlSecondsAfterFinished"], 0);
        let pod = &s["spec"]["template"]["spec"];
        assert_eq!(pod["restartPolicy"], "Never");
        assert_eq!(pod["priorityClassName"], "offload-build");
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["nodeSelector"]["offload/build"], "true");
        let expr = &pod["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]["nodeSelectorTerms"]
            [0]["matchExpressions"][0];
        assert_eq!(expr, &json!({"key": "kubernetes.io/arch", "operator": "In", "values": ["amd64", "arm64"]}));
        assert!(pod["affinity"]["nodeAffinity"].get("preferredDuringSchedulingIgnoredDuringExecution").is_none());
        assert_eq!(
            pod["tolerations"],
            json!([{"key": "offload/build", "operator": "Equal", "value": "dedicated", "effect": "NoSchedule"}])
        );
        let c = &pod["containers"][0];
        assert_eq!(c["name"], "build");
        assert_eq!(c["image"], "reg/base:main");
        assert_eq!(c["command"], json!(["sleep", "3600"]));
        assert_eq!(c["resources"]["requests"], json!({"cpu": "1", "memory": "6Gi", "ephemeral-storage": "10Gi"}));
        assert_eq!(c["resources"]["limits"], json!({"memory": "6Gi"}));
        assert!(c["resources"]["limits"].get("cpu").is_none());
        assert!(c["env"].as_array().unwrap().contains(&json!({"name": "CARGO_BUILD_JOBS", "value": "4"})));
        assert_eq!(s["spec"]["template"]["metadata"]["labels"]["app"], "offload");
    }

    #[test]
    fn placement_and_resources_come_from_the_configuration() {
        let p = Placement {
            node_selector: BTreeMap::new(),
            tolerations: vec![Toleration { key: "gpu".into(), value: None, effect: None }],
            priority_class: None,
            avoid_node_labels: vec!["example.com/slow-disk".into(), "slow".into()],
        };
        let r = Resources {
            cpu: 0.5,
            memory: "8192Mi".into(),
            memory_mib: 8192,
            ephemeral_storage: "20Gi".into(),
            cargo_jobs: 2,
            timeout: 600,
        };
        let s = make(&p, &r);
        assert_eq!(s["spec"]["activeDeadlineSeconds"], 600);
        let pod = &s["spec"]["template"]["spec"];
        assert!(pod.get("priorityClassName").is_none());
        assert_eq!(pod["nodeSelector"], json!({}));
        assert_eq!(pod["tolerations"], json!([{"key": "gpu", "operator": "Exists"}]));
        let pref = &pod["affinity"]["nodeAffinity"]["preferredDuringSchedulingIgnoredDuringExecution"][0];
        assert_eq!(pref["weight"], 100);
        assert_eq!(
            pref["preference"]["matchExpressions"],
            json!([
                {"key": "example.com/slow-disk", "operator": "DoesNotExist"},
                {"key": "slow", "operator": "DoesNotExist"},
            ])
        );
        let c = &pod["containers"][0];
        assert_eq!(c["command"], json!(["sleep", "600"]));
        assert_eq!(c["resources"]["requests"], json!({"cpu": "0.5", "memory": "8192Mi", "ephemeral-storage": "20Gi"}));
        assert_eq!(c["resources"]["limits"], json!({"memory": "8192Mi"}));
        assert!(c["env"].as_array().unwrap().contains(&json!({"name": "CARGO_BUILD_JOBS", "value": "2"})));
    }

    #[test]
    fn cache_host_path_mounts_volume_and_sets_soft_node_affinity() {
        let arch = ["amd64".to_string()];
        let paths = vec!["target".to_string()];
        let mut p = placement();
        p.avoid_node_labels = vec!["example.com/slow-disk".into()];
        let s = spec(
            &Job {
                name: "offload-widget-1234abcd",
                run_id: "1234abcd",
                image: "reg/base:main",
                workdir: "/home/runner/_work/widget/widget",
                arch: &arch,
                placement: &p,
                resources: &resources(),
                base: None,
                ports: &[],
                cache: Some(crate::backend::JobCache {
                    key: "widget-0123456789abcdef",
                    paths: &paths,
                    preferred_node: Some("build-node-1"),
                }),
            },
            Some(Path::new("/var/cache/offload")),
        );
        let pod = &s["spec"]["template"]["spec"];
        assert_eq!(
            pod["volumes"],
            json!([{"name": "offload-cache", "hostPath": {"path": "/var/cache/offload/widget-0123456789abcdef", "type": "DirectoryOrCreate"}}])
        );
        let c = &pod["containers"][0];
        assert_eq!(c["volumeMounts"], json!([{"name": "offload-cache", "mountPath": "/var/cache/offload"}]));
        let init = &pod["initContainers"][0];
        assert_eq!(init["command"], json!(["chmod", "0777", "/var/cache/offload"]));
        assert_eq!(init["securityContext"]["runAsUser"], 0);
        assert_eq!(init["volumeMounts"], c["volumeMounts"]);
        assert!(
            c["env"].as_array().unwrap().contains(&json!({"name": "OFFLOAD_CACHE_DIR", "value": "/var/cache/offload"}))
        );
        let prefs =
            pod["affinity"]["nodeAffinity"]["preferredDuringSchedulingIgnoredDuringExecution"].as_array().unwrap();
        assert_eq!(prefs.len(), 2);
        assert_eq!(prefs[0]["weight"], 100);
        assert_eq!(prefs[1]["weight"], 50);
        assert_eq!(
            prefs[1]["preference"]["matchFields"][0],
            json!({"key": "metadata.name", "operator": "In", "values": ["build-node-1"]})
        );
    }

    #[test]
    fn names_are_valid_kubernetes_names() {
        assert_eq!(job_name("My_Repo.rs", "ab12cd34"), "offload-my-repo-rs-ab12cd34");
        assert!(job_name(&"x".repeat(100), "ab12cd34").len() <= 63);
    }
}
