use super::*;

#[tokio::test]
async fn reset_times_cool_down_only_the_limited_route() {
    for stream in [false, true] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let seen = attempts.clone();
        let app = Router::new().route("/v1/chat/completions",post(move |Json(body):Json<Value>| {
            seen.fetch_add(1,Ordering::SeqCst);
            async move {
                if body["model"] == "independent" {
                    return sse(OPENAI_TEXT);
                }
                if stream {
                    return sse("data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"rate limit\",\"resets_in_seconds\":45}}\n\n");
                }
                (StatusCode::TOO_MANY_REQUESTS,[("retry-after","stale")],Json(json!({"error":{"reset_after":45}}))).into_response()
            }
        }));
        let (url, server) = serve(app).await;
        let mut settings = config(format!("{url}/v1"));
        settings.model = format!("limited-{stream}");
        let provider = Provider::new(settings.clone()).unwrap();
        let start = Instant::now();
        let error = provider
            .stream(user_messages(), |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(is_overflow(&error), Some(false));
        let deadline = retry_until(&error).unwrap();
        assert!(deadline >= start + Duration::from_secs(45));
        assert!(deadline <= Instant::now() + Duration::from_secs(45));
        // A second request must stop at the route cooldown before transport.
        let limited = provider
            .stream(user_messages(), |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(retry_until(&limited), Some(deadline));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        settings.model = "independent".into();
        let other = Provider::new(settings).unwrap();
        other.stream(user_messages(), |_| Ok(())).await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.abort();
    }
}
