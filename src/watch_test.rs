#[cfg(test)]
mod tests {
    use crate::ClientBuilder;
    use futures::TryStreamExt;
    use k8s_openapi::api::authentication::v1::TokenReview;
    use k8s_openapi::api::core::v1::{ConfigMap, Node, Pod};
    use kube::api::{
        Api, DeleteParams, ListParams, Patch, PatchParams, PostParams, WatchEvent, WatchParams,
    };
    use kube::CustomResource;
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::time::Duration;

    #[derive(CustomResource, Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq)]
    #[kube(
        group = "example.com",
        version = "v1",
        kind = "Widget",
        plural = "widgets",
        namespaced
    )]
    struct WidgetSpec {
        replicas: i32,
    }

    fn pod_with_labels(name: &str, labels: &[(&str, &str)]) -> Pod {
        let mut pod = Pod::default();
        pod.metadata.name = Some(name.to_string());
        if !labels.is_empty() {
            pod.metadata.labels = Some(
                labels
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect::<BTreeMap<_, _>>(),
            );
        }
        pod
    }

    #[tokio::test]
    async fn test_list_returns_live_resource_version() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let empty = pods.list(&ListParams::default()).await.unwrap();
        assert_eq!(empty.metadata.resource_version.as_deref(), Some("1"));

        pods.create(&PostParams::default(), &pod_with_labels("p1", &[]))
            .await
            .unwrap();
        let after_create = pods.list(&ListParams::default()).await.unwrap();
        assert_eq!(after_create.metadata.resource_version.as_deref(), Some("2"));

        pods.patch(
            "p1",
            &PatchParams::default(),
            &Patch::Merge(json!({"metadata": {"labels": {"k": "v"}}})),
        )
        .await
        .unwrap();
        let after_patch = pods.list(&ListParams::default()).await.unwrap();
        assert_eq!(after_patch.metadata.resource_version.as_deref(), Some("3"));

        pods.delete("p1", &DeleteParams::default()).await.unwrap();
        let after_delete = pods.list(&ListParams::default()).await.unwrap();
        assert_eq!(after_delete.metadata.resource_version.as_deref(), Some("4"));
    }

    #[tokio::test]
    async fn test_watch_initial_snapshot_and_live_events() {
        let client = ClientBuilder::new()
            .with_object(pod_with_labels("seeded", &[("tier", "seed")]))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let mut stream = Box::pin(pods.watch(&WatchParams::default(), "0").await.unwrap());

        // Initial snapshot emits ADDED for seeded pod
        let ev = stream.try_next().await.unwrap().unwrap();
        match ev {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("seeded")),
            other => panic!("expected Added, got {other:?}"),
        }

        // Live create
        pods.create(&PostParams::default(), &pod_with_labels("live", &[]))
            .await
            .unwrap();
        let ev = stream.try_next().await.unwrap().unwrap();
        match ev {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("live")),
            other => panic!("expected Added, got {other:?}"),
        }

        // Live modify
        pods.patch(
            "live",
            &PatchParams::default(),
            &Patch::Merge(json!({"metadata": {"labels": {"ready": "yes"}}})),
        )
        .await
        .unwrap();
        let ev = stream.try_next().await.unwrap().unwrap();
        match ev {
            WatchEvent::Modified(p) => {
                assert_eq!(p.metadata.name.as_deref(), Some("live"));
                assert_eq!(
                    p.metadata
                        .labels
                        .as_ref()
                        .and_then(|l| l.get("ready"))
                        .map(String::as_str),
                    Some("yes")
                );
            }
            other => panic!("expected Modified, got {other:?}"),
        }

        // Live delete
        pods.delete("live", &DeleteParams::default()).await.unwrap();
        let ev = stream.try_next().await.unwrap().unwrap();
        match ev {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("live")),
            other => panic!("expected Deleted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_list_then_watch_replay_from_rv() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        pods.create(&PostParams::default(), &pod_with_labels("before", &[]))
            .await
            .unwrap();

        let list = pods.list(&ListParams::default()).await.unwrap();
        let list_rv = list.metadata.resource_version.unwrap();

        // Mutations occurring between LIST and WATCH must be replayed
        pods.create(&PostParams::default(), &pod_with_labels("between", &[]))
            .await
            .unwrap();
        pods.delete("between", &DeleteParams::default())
            .await
            .unwrap();

        let mut stream = Box::pin(pods.watch(&WatchParams::default(), &list_rv).await.unwrap());

        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("between")),
            other => panic!("expected Added(between), got {other:?}"),
        }
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("between")),
            other => panic!("expected Deleted(between), got {other:?}"),
        }

        // Followed seamlessly by live events
        pods.create(&PostParams::default(), &pod_with_labels("after", &[]))
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("after")),
            other => panic!("expected Added(after), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_empty_list_replays_transient_create_and_delete() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        // Empty list returns RV "1" (never "0"), so transient events are replayed
        let list = pods.list(&ListParams::default()).await.unwrap();
        let list_rv = list.metadata.resource_version.unwrap();
        assert_eq!(list_rv, "1");

        pods.create(&PostParams::default(), &pod_with_labels("ephemeral", &[]))
            .await
            .unwrap();
        pods.delete("ephemeral", &DeleteParams::default())
            .await
            .unwrap();

        let mut stream = Box::pin(pods.watch(&WatchParams::default(), &list_rv).await.unwrap());

        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("ephemeral")),
            other => panic!("expected Added, got {other:?}"),
        }
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("ephemeral")),
            other => panic!("expected Deleted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_namespace_and_gvr_isolation() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods_a: Api<Pod> = Api::namespaced(client.clone(), "ns-a");
        let pods_b: Api<Pod> = Api::namespaced(client.clone(), "ns-b");
        let pods_all: Api<Pod> = Api::all(client.clone());
        let cms_a: Api<ConfigMap> = Api::namespaced(client, "ns-a");

        let mut ns_a_stream = Box::pin(pods_a.watch(&WatchParams::default(), "1").await.unwrap());
        let mut all_stream = Box::pin(pods_all.watch(&WatchParams::default(), "1").await.unwrap());

        // Create ConfigMap in ns-a and Pod in ns-b (both ignored by ns-a Pod watch)
        let mut cm = ConfigMap::default();
        cm.metadata.name = Some("cm-a".to_string());
        cms_a.create(&PostParams::default(), &cm).await.unwrap();

        pods_b
            .create(&PostParams::default(), &pod_with_labels("pod-b", &[]))
            .await
            .unwrap();
        pods_a
            .create(&PostParams::default(), &pod_with_labels("pod-a", &[]))
            .await
            .unwrap();

        // ns-a stream sees only pod-a
        match ns_a_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("pod-a")),
            other => panic!("expected Added(pod-a), got {other:?}"),
        }

        // cluster-wide Pod watch sees pod-b then pod-a (still ignoring cm-a)
        match all_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("pod-b")),
            other => panic!("expected Added(pod-b), got {other:?}"),
        }
        match all_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("pod-a")),
            other => panic!("expected Added(pod-a), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_cluster_scoped_and_crd_resources() {
        let client = ClientBuilder::new()
            .with_resource::<Widget>()
            .build()
            .await
            .unwrap();
        let nodes: Api<Node> = Api::all(client.clone());
        let widgets: Api<Widget> = Api::namespaced(client, "default");

        let mut node_stream = Box::pin(nodes.watch(&WatchParams::default(), "1").await.unwrap());
        let mut widget_stream =
            Box::pin(widgets.watch(&WatchParams::default(), "1").await.unwrap());

        let mut node = Node::default();
        node.metadata.name = Some("node-1".to_string());
        nodes.create(&PostParams::default(), &node).await.unwrap();

        let widget = Widget::new("w1", WidgetSpec { replicas: 2 });
        widgets
            .create(&PostParams::default(), &widget)
            .await
            .unwrap();

        match node_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(n) => assert_eq!(n.metadata.name.as_deref(), Some("node-1")),
            other => panic!("expected Added(node-1), got {other:?}"),
        }
        match widget_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(w) => {
                assert_eq!(w.metadata.name.as_deref(), Some("w1"));
                assert_eq!(w.spec.replicas, 2);
            }
            other => panic!("expected Added(w1), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_label_selector_transitions() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let wp = WatchParams::default().labels("app=web");
        let mut stream = Box::pin(pods.watch(&wp, "1").await.unwrap());

        // Created without matching label -> no event
        pods.create(
            &PostParams::default(),
            &pod_with_labels("p1", &[("app", "db")]),
        )
        .await
        .unwrap();

        // Update enters selector -> ADDED
        pods.patch(
            "p1",
            &PatchParams::default(),
            &Patch::Merge(json!({"metadata": {"labels": {"app": "web"}}})),
        )
        .await
        .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("p1")),
            other => panic!("expected Added on selector enter, got {other:?}"),
        }

        // Update while matching -> MODIFIED
        let modified = pods
            .patch(
                "p1",
                &PatchParams::default(),
                &Patch::Merge(json!({"metadata": {"annotations": {"note": "hi"}}})),
            )
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Modified(p) => {
                assert_eq!(
                    p.metadata.resource_version,
                    modified.metadata.resource_version
                );
            }
            other => panic!("expected Modified, got {other:?}"),
        }

        // Update leaves selector -> DELETED carrying the new RV
        let left = pods
            .patch(
                "p1",
                &PatchParams::default(),
                &Patch::Merge(json!({"metadata": {"labels": {"app": "db"}}})),
            )
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => {
                assert_eq!(p.metadata.name.as_deref(), Some("p1"));
                assert_eq!(p.metadata.resource_version, left.metadata.resource_version);
            }
            other => panic!("expected Deleted on selector exit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_field_selector_single_object_and_status_transitions() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let by_name = WatchParams::default().fields("metadata.name=target");
        let mut name_stream = Box::pin(pods.watch(&by_name, "1").await.unwrap());

        let by_phase = WatchParams::default().fields("status.phase=Running");
        let mut phase_stream = Box::pin(pods.watch(&by_phase, "1").await.unwrap());

        pods.create(&PostParams::default(), &pod_with_labels("other", &[]))
            .await
            .unwrap();
        pods.create(&PostParams::default(), &pod_with_labels("target", &[]))
            .await
            .unwrap();

        match name_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("target")),
            other => panic!("expected Added(target), got {other:?}"),
        }

        // Transition status.phase into Running -> phase_stream gets ADDED
        pods.patch_status(
            "target",
            &PatchParams::default(),
            &Patch::Merge(json!({"status": {"phase": "Running"}})),
        )
        .await
        .unwrap();
        match phase_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("target")),
            other => panic!("expected Added on phase=Running, got {other:?}"),
        }

        // Transition status.phase out of Running -> phase_stream gets DELETED
        pods.patch_status(
            "target",
            &PatchParams::default(),
            &Patch::Merge(json!({"status": {"phase": "Succeeded"}})),
        )
        .await
        .unwrap();
        match phase_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("target")),
            other => panic!("expected Deleted on phase=Succeeded, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_watch_timeout_seconds_closes_stream() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let wp = WatchParams::default().timeout(5);
        let mut stream = Box::pin(pods.watch(&wp, "1").await.unwrap());

        // Advance 2s and emit a live event; stream must still be open
        tokio::time::advance(Duration::from_secs(2)).await;
        pods.create(&PostParams::default(), &pod_with_labels("in-time", &[]))
            .await
            .unwrap();

        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("in-time")),
            other => panic!("expected Added(in-time), got {other:?}"),
        }

        // Advance past the 5s timeout -> stream closes cleanly with None
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(stream.try_next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_watch_errors_for_invalid_rv_unsupported_verb_and_unregistered() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client.clone(), "default");

        // Invalid resourceVersion -> 400 BadRequest
        let err = match pods.watch(&WatchParams::default(), "not-a-number").await {
            Ok(_) => panic!("expected 400 for invalid resourceVersion"),
            Err(e) => e,
        };
        match err {
            kube::Error::Api(status) => {
                assert_eq!(status.code, 400);
                assert_eq!(status.reason, "BadRequest");
            }
            other => panic!("expected Api 400, got {other:?}"),
        }

        // Unsupported verb ("watch" not supported on TokenReview) -> 405
        let reviews: Api<TokenReview> = Api::all(client.clone());
        let err = match reviews.watch(&WatchParams::default(), "1").await {
            Ok(_) => panic!("expected 405 for unsupported watch verb"),
            Err(e) => e,
        };
        match err {
            kube::Error::Api(status) => assert_eq!(status.code, 405),
            other => panic!("expected Api 405, got {other:?}"),
        }

        // Unregistered resource -> 404
        let req = http::Request::get("/apis/example.com/v1/unknowns?watch=true")
            .body(Vec::new())
            .unwrap();
        let err = client.request_text(req).await.unwrap_err();
        match err {
            kube::Error::Api(status) => assert_eq!(status.code, 404),
            other => panic!("expected Api 404, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_cascade_delete_and_finalizer_events() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let mut owner = pod_with_labels("owner", &[]);
        owner.metadata.finalizers = Some(vec!["example.com/hold".to_string()]);
        let owner = pods.create(&PostParams::default(), &owner).await.unwrap();

        let mut child = pod_with_labels("child", &[]);
        child.metadata.owner_references = Some(vec![
            k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                api_version: "v1".to_string(),
                kind: "Pod".to_string(),
                name: "owner".to_string(),
                uid: owner.metadata.uid.unwrap(),
                ..Default::default()
            },
        ]);
        pods.create(&PostParams::default(), &child).await.unwrap();

        let list_rv = pods
            .list(&ListParams::default())
            .await
            .unwrap()
            .metadata
            .resource_version
            .unwrap();
        let mut stream = Box::pin(pods.watch(&WatchParams::default(), &list_rv).await.unwrap());

        // Deleting held owner emits MODIFIED with deletionTimestamp
        pods.delete("owner", &DeleteParams::default())
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Modified(p) => {
                assert_eq!(p.metadata.name.as_deref(), Some("owner"));
                assert!(p.metadata.deletion_timestamp.is_some());
            }
            other => panic!("expected Modified(owner), got {other:?}"),
        }

        // Clearing finalizer emits DELETED for owner and cascade DELETED for child
        pods.patch(
            "owner",
            &PatchParams::default(),
            &Patch::Merge(json!({"metadata": {"finalizers": null}})),
        )
        .await
        .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("owner")),
            other => panic!("expected Deleted(owner), got {other:?}"),
        }
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("child")),
            other => panic!("expected Deleted(child), got {other:?}"),
        }
    }
}
