use bytes::Bytes;
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use tokio::runtime::Runtime;

mod helpers;
use helpers::*;

fn bench_webdav_ops(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();
    let mut group = c.benchmark_group("webdav_ops");

    // Router + state built once; untimed setup prepares fixtures per bench.
    let state = create_test_app_state();
    let app = create_test_router(state.clone());

    // MKCOL benchmark: setup (untimed) removes the collection, timed op creates it.
    group.bench_function("mkcol", |b| {
        b.iter_batched(
            || {
                rt.block_on(async {
                    make_request(&app, "DELETE", "/bench_dir", Bytes::new()).await;
                })
            },
            |_| {
                rt.block_on(async {
                    make_request(&app, "MKCOL", "/bench_dir", Bytes::new()).await;
                })
            },
            BatchSize::PerIteration,
        )
    });

    // PROPFIND with different item counts: collections built once (untimed),
    // the timed operation is the PROPFIND itself.
    for &item_count in &[10usize, 100, 1000] {
        rt.block_on(async {
            make_request(&app, "MKCOL", &format!("/prop_dir_{}", item_count), Bytes::new()).await;
            for i in 0..item_count {
                let body = generate_test_body(64);
                make_request(&app, "PUT", &format!("/prop_dir_{}/file_{}.txt", item_count, i), body).await;
            }
        });

        group.bench_with_input(
            BenchmarkId::new("propfind", item_count),
            &item_count,
            |b, &item_count| {
                b.iter(|| {
                    rt.block_on(async {
                        make_request(&app, "PROPFIND", &format!("/prop_dir_{}", item_count), Bytes::new()).await;
                    })
                })
            },
        );
    }

    // DELETE single file: setup (untimed) re-creates the file, timed op deletes it.
    group.bench_function("delete/file", |b| {
        b.iter_batched(
            || {
                let body = generate_test_body(1024);
                rt.block_on(async {
                    make_request(&app, "PUT", "/to_delete.txt", body).await;
                })
            },
            |_| {
                rt.block_on(async {
                    make_request(&app, "DELETE", "/to_delete.txt", Bytes::new()).await;
                })
            },
            BatchSize::PerIteration,
        )
    });

    // DELETE recursive (collection with children): setup (untimed) rebuilds the
    // collection, the timed op deletes children + collection.
    for &child_count in &[10usize, 100] {
        group.bench_with_input(
            BenchmarkId::new("delete/recursive", child_count),
            &child_count,
            |b, &child_count| {
                b.iter_batched(
                    || {
                        rt.block_on(async {
                            make_request(&app, "MKCOL", "/del_dir", Bytes::new()).await;
                            for i in 0..child_count {
                                let body = generate_test_body(64);
                                make_request(&app, "PUT", &format!("/del_dir/file_{}.txt", i), body).await;
                            }
                        })
                    },
                    |_| {
                        rt.block_on(async {
                            for i in 0..child_count {
                                make_request(&app, "DELETE", &format!("/del_dir/file_{}.txt", i), Bytes::new()).await;
                            }
                            make_request(&app, "DELETE", "/del_dir", Bytes::new()).await;
                        })
                    },
                    BatchSize::PerIteration,
                )
            },
        );
    }

    // PROPFIND depth:0 (single item metadata): fixture built once (untimed).
    rt.block_on(async {
        let body = generate_test_body(1024);
        make_request(&app, "PUT", "/single.txt", body).await;
    });
    group.bench_function("propfind/depth0", |b| {
        b.iter(|| {
            rt.block_on(async {
                use axum::body::Body;
                use axum::http::Request;
                use tower::ServiceExt;
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("PROPFIND")
                            .uri("/single.txt")
                            .header("Depth", "0")
                            .body(Body::from(Bytes::new()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                std::hint::black_box(response.status());
            })
        })
    });

    group.finish();
}

criterion_group!(benches, bench_webdav_ops);
criterion_main!(benches);
