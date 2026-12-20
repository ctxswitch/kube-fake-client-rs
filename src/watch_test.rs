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

        let wp = WatchParams::default().disable_bookmarks().timeout(5);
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

    #[tokio::test(start_paused = true)]
    async fn test_watch_timeout_emits_bookmark_when_enabled() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        // WatchParams::default() has bookmarks enabled
        let wp = WatchParams::default().timeout(5);
        let mut stream = Box::pin(pods.watch(&wp, "1").await.unwrap());

        let created = pods
            .create(&PostParams::default(), &pod_with_labels("p1", &[]))
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("p1")),
            other => panic!("expected Added(p1), got {other:?}"),
        }

        // Advance past timeout -> emits final Bookmark carrying current RV, then closes
        tokio::time::advance(Duration::from_secs(6)).await;
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Bookmark(bm) => {
                assert_eq!(bm.types.api_version, "v1");
                assert_eq!(bm.types.kind, "Pod");
                assert_eq!(
                    Some(bm.metadata.resource_version),
                    created.metadata.resource_version
                );
                assert!(bm.metadata.annotations.is_empty());
            }
            other => panic!("expected Bookmark, got {other:?}"),
        }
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

    #[tokio::test]
    async fn test_watch_set_based_label_selector_and_invalid_selector_400() {
        let client = ClientBuilder::new()
            .with_object(pod_with_labels("prod-pod", &[("env", "prod")]))
            .with_object(pod_with_labels("dev-pod", &[("env", "dev")]))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        // kube form-encodes spaces as `+`, so `env in (prod,staging)` tests `+` decoding
        let wp = WatchParams::default().labels("env in (prod,staging)");
        let mut stream = Box::pin(pods.watch(&wp, "0").await.unwrap());

        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("prod-pod")),
            other => panic!("expected Added(prod-pod), got {other:?}"),
        }

        // Create matching staging pod -> delivered
        pods.create(
            &PostParams::default(),
            &pod_with_labels("staging-pod", &[("env", "staging")]),
        )
        .await
        .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("staging-pod")),
            other => panic!("expected Added(staging-pod), got {other:?}"),
        }

        // Invalid labelSelector returns 400 BadRequest
        let bad = WatchParams::default().labels("env in prod");
        let err = match pods.watch(&bad, "1").await {
            Ok(_) => panic!("expected 400 for invalid labelSelector"),
            Err(e) => e,
        };
        match err {
            kube::Error::Api(status) => {
                assert_eq!(status.code, 400);
                assert_eq!(status.reason, "BadRequest");
            }
            other => panic!("expected Api 400, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_field_selector_double_eq_and_not_eq() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let eq_wp = WatchParams::default().fields("metadata.name==target");
        let mut eq_stream = Box::pin(pods.watch(&eq_wp, "1").await.unwrap());

        let ne_wp = WatchParams::default().fields("metadata.name!=ignored");
        let mut ne_stream = Box::pin(pods.watch(&ne_wp, "1").await.unwrap());

        pods.create(&PostParams::default(), &pod_with_labels("ignored", &[]))
            .await
            .unwrap();
        pods.create(&PostParams::default(), &pod_with_labels("target", &[]))
            .await
            .unwrap();

        match eq_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("target")),
            other => panic!("expected Added(target) for == selector, got {other:?}"),
        }
        match ne_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("target")),
            other => panic!("expected Added(target) for != selector, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_watch_timeout_zero_does_not_close_and_invalid_timeout_returns_400() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client.clone(), "default");

        // timeoutSeconds=0 means "no client timeout" and must keep streaming
        let wp = WatchParams::default().timeout(0);
        let mut stream = Box::pin(pods.watch(&wp, "1").await.unwrap());

        tokio::time::advance(Duration::from_secs(600)).await;
        pods.create(&PostParams::default(), &pod_with_labels("still-open", &[]))
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("still-open")),
            other => panic!("expected Added(still-open), got {other:?}"),
        }

        // Non-numeric timeoutSeconds -> 400
        let req =
            http::Request::get("/api/v1/namespaces/default/pods?watch=true&timeoutSeconds=abc")
                .body(Vec::new())
                .unwrap();
        let err = client.request_text(req).await.unwrap_err();
        match err {
            kube::Error::Api(status) => assert_eq!(status.code, 400),
            other => panic!("expected Api 400, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_finalizer_removal_filters_on_pre_deletion_labels() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let mut pod = pod_with_labels("held", &[("app", "web")]);
        pod.metadata.finalizers = Some(vec!["example.com/hold".to_string()]);
        pods.create(&PostParams::default(), &pod).await.unwrap();
        pods.delete("held", &DeleteParams::default()).await.unwrap();

        let rv = pods
            .list(&ListParams::default())
            .await
            .unwrap()
            .metadata
            .resource_version
            .unwrap();

        let mut web_stream = Box::pin(
            pods.watch(&WatchParams::default().labels("app=web"), &rv)
                .await
                .unwrap(),
        );
        let mut other_stream = Box::pin(
            pods.watch(&WatchParams::default().labels("app=other"), &rv)
                .await
                .unwrap(),
        );

        // Simultaneously remove last finalizer and mutate label from web -> other
        pods.patch(
            "held",
            &PatchParams::default(),
            &Patch::Merge(json!({
                "metadata": {
                    "finalizers": null,
                    "labels": {"app": "other"}
                }
            })),
        )
        .await
        .unwrap();

        // Watcher for `app=web` must receive DELETED
        match web_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("held")),
            other => panic!("expected Deleted(held) for app=web, got {other:?}"),
        }

        // Watcher for `app=other` must NOT get a phantom DELETED; next event must be a newly created pod
        pods.create(
            &PostParams::default(),
            &pod_with_labels("real-other", &[("app", "other")]),
        )
        .await
        .unwrap();
        match other_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("real-other")),
            other => panic!("expected Added(real-other), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_empty_rv_future_rv_orphan_delete_and_concurrent_watchers() {
        let client = ClientBuilder::new()
            .with_object(pod_with_labels("seed", &[]))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        // Empty resourceVersion snapshots current objects
        let mut empty_rv_stream = Box::pin(pods.watch(&WatchParams::default(), "").await.unwrap());
        match empty_rv_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("seed")),
            other => panic!("expected Added(seed), got {other:?}"),
        }
        // Dropping one watcher mid-wait must not affect other watchers
        drop(empty_rv_stream);

        // Future resourceVersion waits until RV advances past it
        let mut future_stream = Box::pin(pods.watch(&WatchParams::default(), "5").await.unwrap());

        // Orphan delete emits MODIFIED (orphan mark) -> MODIFIED (child ownerRef stripped) -> DELETED
        let owner = pods
            .create(&PostParams::default(), &pod_with_labels("owner", &[]))
            .await
            .unwrap(); // RV 3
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
        pods.create(&PostParams::default(), &child).await.unwrap(); // RV 4
        let rv_before_orphan = pods
            .list(&ListParams::default())
            .await
            .unwrap()
            .metadata
            .resource_version
            .unwrap();

        let mut orphan_stream = Box::pin(
            pods.watch(&WatchParams::default(), &rv_before_orphan)
                .await
                .unwrap(),
        );
        pods.delete("owner", &DeleteParams::orphan()).await.unwrap(); // RVs 5, 6, 7

        match orphan_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Modified(p) => {
                assert_eq!(p.metadata.name.as_deref(), Some("owner"));
                assert!(p.metadata.deletion_timestamp.is_some());
            }
            other => panic!("expected Modified(owner), got {other:?}"),
        }
        match orphan_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Modified(p) => {
                assert_eq!(p.metadata.name.as_deref(), Some("child"));
                assert!(p.metadata.owner_references.is_none());
            }
            other => panic!("expected Modified(child), got {other:?}"),
        }
        match orphan_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("owner")),
            other => panic!("expected Deleted(owner), got {other:?}"),
        }

        // Future stream watching from RV 5 sees RV 6 (child Modified) and RV 7 (owner Deleted), skipping <= 5
        match future_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Modified(p) => assert_eq!(p.metadata.name.as_deref(), Some("child")),
            other => panic!("expected future Modified(child), got {other:?}"),
        }
        match future_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Deleted(p) => assert_eq!(p.metadata.name.as_deref(), Some("owner")),
            other => panic!("expected future Deleted(owner), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_list_interceptor_override_carries_live_rv_into_watch() {
        use crate::interceptor;

        let client = ClientBuilder::new()
            .with_interceptor_funcs(interceptor::Funcs::new().list(|_ctx| Ok(Some(vec![]))))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        pods.create(&PostParams::default(), &pod_with_labels("hidden", &[]))
            .await
            .unwrap();
        let list = pods.list(&ListParams::default()).await.unwrap();
        assert!(list.items.is_empty());
        let rv = list.metadata.resource_version.unwrap();
        assert_eq!(rv, "2");

        let mut stream = Box::pin(pods.watch(&WatchParams::default(), &rv).await.unwrap());
        pods.create(&PostParams::default(), &pod_with_labels("after", &[]))
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("after")),
            other => panic!("expected Added(after), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_send_initial_events_emits_bookmark_then_live() {
        let client = ClientBuilder::new()
            .with_object(pod_with_labels("seeded-1", &[("app", "web")]))
            .with_object(pod_with_labels("ignored", &[("app", "db")]))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let wp = WatchParams::streaming_lists().labels("app=web");
        let mut stream = Box::pin(pods.watch(&wp, "").await.unwrap());

        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("seeded-1")),
            other => panic!("expected Added(seeded-1), got {other:?}"),
        }
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Bookmark(bm) => {
                assert_eq!(bm.types.api_version, "v1");
                assert_eq!(bm.types.kind, "Pod");
                assert_eq!(
                    bm.metadata
                        .annotations
                        .get("k8s.io/initial-events-end")
                        .map(String::as_str),
                    Some("true")
                );
            }
            other => panic!("expected initial-events-end Bookmark, got {other:?}"),
        }

        // Live event after initial-events-end bookmark
        pods.create(
            &PostParams::default(),
            &pod_with_labels("live-web", &[("app", "web")]),
        )
        .await
        .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("live-web")),
            other => panic!("expected Added(live-web), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_watch_send_initial_events_and_resource_version_match_validation() {
        let client = ClientBuilder::new().build().await.unwrap();

        for (query, expected_substr) in [
            (
                "watch=true&sendInitialEvents=true&resourceVersionMatch=NotOlderThan",
                "allowWatchBookmarks",
            ),
            (
                "watch=true&sendInitialEvents=true&allowWatchBookmarks=true",
                "NotOlderThan",
            ),
            (
                "watch=true&sendInitialEvents=true&allowWatchBookmarks=true&resourceVersionMatch=Exact",
                "NotOlderThan",
            ),
            (
                "watch=true&resourceVersionMatch=NotOlderThan",
                "sendInitialEvents",
            ),
        ] {
            let req = http::Request::get(format!("/api/v1/namespaces/default/pods?{query}"))
                .body(Vec::new())
                .unwrap();
            let err = client.request_text(req).await.unwrap_err();
            match err {
                kube::Error::Api(status) => {
                    assert_eq!(status.code, 400, "query: {query}");
                    assert_eq!(status.reason, "BadRequest", "query: {query}");
                    assert!(
                        status.message.contains(expected_substr),
                        "query: {query}, msg: {}",
                        status.message
                    );
                }
                other => panic!("expected Api 400 for {query}, got {other:?}"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_watch_timeout_bookmark_uses_cursor_not_unseen_rv_and_never_regresses() {
        let client = ClientBuilder::new().build().await.unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        // 1. Write racing with timeout: bookmark must NOT skip the undelivered event
        let mut stream = Box::pin(
            pods.watch(&WatchParams::default().timeout(5), "1")
                .await
                .unwrap(),
        );
        // Poll once so the stream enters `select(deadline, wait)` at cursor=1
        tokio::select! {
            _ = stream.try_next() => panic!("stream should be waiting"),
            _ = tokio::task::yield_now() => {}
        }
        // Advance past timeout AND create a pod before polling again
        tokio::time::advance(Duration::from_secs(6)).await;
        pods.create(&PostParams::default(), &pod_with_labels("racing", &[]))
            .await
            .unwrap(); // RV 2

        let resume_rv = match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Bookmark(bm) => bm.metadata.resource_version,
            other => panic!("expected Bookmark, got {other:?}"),
        };
        assert_eq!(resume_rv, "1");
        assert!(stream.try_next().await.unwrap().is_none());

        // Reconnecting from the bookmark RV delivers the racing pod with zero event loss
        let mut resumed = Box::pin(
            pods.watch(&WatchParams::default(), &resume_rv)
                .await
                .unwrap(),
        );
        match resumed.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("racing")),
            other => panic!("expected Added(racing) after reconnect, got {other:?}"),
        }

        // 2. Future RV timeout bookmark keeps cursor (100) and never regresses to current RV (2)
        let mut future_stream = Box::pin(
            pods.watch(&WatchParams::default().timeout(5), "100")
                .await
                .unwrap(),
        );
        tokio::time::advance(Duration::from_secs(6)).await;
        match future_stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Bookmark(bm) => assert_eq!(bm.metadata.resource_version, "100"),
            other => panic!("expected Bookmark(100), got {other:?}"),
        }
        assert!(future_stream.try_next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_watch_interceptor_error_override_and_passthrough() {
        use crate::interceptor;
        use std::sync::{Arc, Mutex};

        // 1. Error injection before streaming
        let err_client = ClientBuilder::new()
            .with_interceptor_funcs(interceptor::Funcs::new().watch(|ctx| {
                assert_eq!(ctx.namespace, Some("default"));
                assert_eq!(ctx.params.label_selector.as_deref(), Some("app=web"));
                assert_eq!(ctx.resource_version, Some("1"));
                assert!(ctx.params.bookmarks);
                Err(crate::Error::Internal("injected watch error".into()))
            }))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(err_client, "default");
        let wp = WatchParams::default().labels("app=web");
        let err = match pods.watch(&wp, "1").await {
            Ok(_) => panic!("expected intercepted error"),
            Err(e) => e,
        };
        match err {
            kube::Error::Api(status) => {
                assert_eq!(status.code, 500);
                assert!(status.message.contains("injected watch error"));
            }
            other => panic!("expected Api 500, got {other:?}"),
        }

        // 2. Canned override (bare object, bare object with `type`+`object`+`kind` fields,
        //    and explicit ERROR envelope for 410 Gone)
        let canned_client = ClientBuilder::new()
            .with_interceptor_funcs(interceptor::Funcs::new().watch(|_ctx| {
                Ok(Some(vec![
                    json!({
                        "apiVersion": "v1",
                        "kind": "Pod",
                        "metadata": {"name": "canned-pod", "namespace": "default"}
                    }),
                    json!({
                        "apiVersion": "v1",
                        "kind": "Pod",
                        "type": "ADDED",
                        "object": "not-an-envelope",
                        "metadata": {"name": "tricky-pod", "namespace": "default"}
                    }),
                    json!({
                        "type": "ERROR",
                        "object": {
                            "kind": "Status",
                            "apiVersion": "v1",
                            "status": "Failure",
                            "message": "too old resource version: 1 (42)",
                            "reason": "Expired",
                            "code": 410
                        }
                    }),
                ]))
            }))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(canned_client, "default");
        let mut stream = Box::pin(pods.watch(&WatchParams::default(), "1").await.unwrap());

        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("canned-pod")),
            other => panic!("expected Added(canned-pod), got {other:?}"),
        }
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("tricky-pod")),
            other => panic!("expected Added(tricky-pod), got {other:?}"),
        }
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Error(status) => {
                assert_eq!(status.code, 410);
                assert_eq!(status.reason, "Expired");
            }
            other => panic!("expected Error(410), got {other:?}"),
        }
        assert!(stream.try_next().await.unwrap().is_none());

        // 3. Passthrough (Ok(None)) tracks calls and runs real watch
        let count = Arc::new(Mutex::new(0usize));
        let count_ref = Arc::clone(&count);
        let pass_client = ClientBuilder::new()
            .with_interceptor_funcs(interceptor::Funcs::new().watch(move |_ctx| {
                *count_ref.lock().unwrap() += 1;
                Ok(None)
            }))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(pass_client, "default");
        let mut stream = Box::pin(pods.watch(&WatchParams::default(), "1").await.unwrap());
        assert_eq!(*count.lock().unwrap(), 1);

        pods.create(&PostParams::default(), &pod_with_labels("real-pod", &[]))
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            WatchEvent::Added(p) => assert_eq!(p.metadata.name.as_deref(), Some("real-pod")),
            other => panic!("expected Added(real-pod), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_kube_runtime_watcher_default_list_watch() {
        use kube::runtime::watcher::{self, Event};

        let client = ClientBuilder::new()
            .with_object(pod_with_labels("initial", &[]))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let mut stream = Box::pin(watcher::watcher(pods.clone(), watcher::Config::default()));

        assert!(matches!(
            stream.try_next().await.unwrap().unwrap(),
            Event::Init
        ));
        match stream.try_next().await.unwrap().unwrap() {
            Event::InitApply(p) => assert_eq!(p.metadata.name.as_deref(), Some("initial")),
            other => panic!("expected InitApply(initial), got {other:?}"),
        }
        assert!(matches!(
            stream.try_next().await.unwrap().unwrap(),
            Event::InitDone
        ));

        pods.create(&PostParams::default(), &pod_with_labels("created", &[]))
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            Event::Apply(p) => assert_eq!(p.metadata.name.as_deref(), Some("created")),
            other => panic!("expected Apply(created), got {other:?}"),
        }

        pods.delete("created", &DeleteParams::default())
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            Event::Delete(p) => assert_eq!(p.metadata.name.as_deref(), Some("created")),
            other => panic!("expected Delete(created), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_kube_runtime_watcher_streaming_lists() {
        use kube::runtime::watcher::{self, Event};

        let client = ClientBuilder::new()
            .with_object(pod_with_labels("seeded", &[]))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        let cfg = watcher::Config::default().streaming_lists();
        let mut stream = Box::pin(watcher::watcher(pods.clone(), cfg));

        assert!(matches!(
            stream.try_next().await.unwrap().unwrap(),
            Event::Init
        ));
        match stream.try_next().await.unwrap().unwrap() {
            Event::InitApply(p) => assert_eq!(p.metadata.name.as_deref(), Some("seeded")),
            other => panic!("expected InitApply(seeded), got {other:?}"),
        }
        assert!(matches!(
            stream.try_next().await.unwrap().unwrap(),
            Event::InitDone
        ));

        pods.create(&PostParams::default(), &pod_with_labels("after-init", &[]))
            .await
            .unwrap();
        match stream.try_next().await.unwrap().unwrap() {
            Event::Apply(p) => assert_eq!(p.metadata.name.as_deref(), Some("after-init")),
            other => panic!("expected Apply(after-init), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_kube_runtime_await_condition() {
        use crate::interceptor;
        use kube::runtime::wait::await_condition;
        use std::sync::Arc;
        use tokio::sync::Notify;

        // Signal when the watch request actually starts so the status patch
        // deterministically exercises the live watch stream rather than initial list.
        let watch_started = Arc::new(Notify::new());
        let watch_started_hook = Arc::clone(&watch_started);

        let client = ClientBuilder::new()
            .with_interceptor_funcs(interceptor::Funcs::new().watch(move |_ctx| {
                watch_started_hook.notify_one();
                Ok(None)
            }))
            .build()
            .await
            .unwrap();
        let pods: Api<Pod> = Api::namespaced(client, "default");

        pods.create(&PostParams::default(), &pod_with_labels("worker", &[]))
            .await
            .unwrap();

        let pods_bg = pods.clone();
        let updater = tokio::spawn(async move {
            watch_started.notified().await;
            pods_bg
                .patch_status(
                    "worker",
                    &PatchParams::default(),
                    &Patch::Merge(json!({"status": {"phase": "Running"}})),
                )
                .await
                .unwrap();
        });

        let ready = await_condition(pods, "worker", |pod: Option<&Pod>| {
            pod.and_then(|p| p.status.as_ref())
                .and_then(|s| s.phase.as_deref())
                == Some("Running")
        })
        .await
        .unwrap()
        .unwrap();

        updater.await.unwrap();
        assert_eq!(ready.metadata.name.as_deref(), Some("worker"));
        assert_eq!(
            ready.status.as_ref().and_then(|s| s.phase.as_deref()),
            Some("Running")
        );
    }
}
