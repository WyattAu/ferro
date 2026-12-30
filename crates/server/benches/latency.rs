use bytes::Bytes;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use tokio::runtime::Runtime;

mod helpers;
use helpers::*;

fn bench_request_latency(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();
    let mut group = c.benchmark_group("request_latency");

    // Router + state are built once; the timed section is the request itself.
    let state = create_test_app_state();
    let app = create_test_router(state.clone());

    let sizes: &[usize] = &[1024, 1024 * 1024, 10 * 1024 * 1024];
    let size_labels: &[&str] = &["1KB", "1MB", "10MB"];

    for (size, label) in sizes.iter().zip(size_labels.iter()) {
        let body = generate_test_body(*size);

        // PUT latency (overwrites in place)
        group.bench_with_input(BenchmarkId::new("put", label), size, |b, _| {
            b.iter(|| {
                rt.block_on(async {
                    make_request(&app, "PUT", "/bench.txt", body.clone()).await;
                })
            })
        });

        // GET latency (file must exist)
        group.bench_with_input(BenchmarkId::new("get", label), size, |b, &size| {
            // Setup (untimed): create the file, then measure repeated GETs.
            rt.block_on(create_test_file(&state, "/bench.txt", size));
            b.iter(|| {
                rt.block_on(async {
                    make_request(&app, "GET", "/bench.txt", Bytes::new()).await;
                })
            })
        });

        // DELETE latency (file re-created in untimed setup per iteration)
        group.bench_with_input(BenchmarkId::new("delete", label), size, |b, &size| {
            b.iter_batched(
                || rt.block_on(create_test_file(&state, "/bench.txt", size)),
                |_| {
                    rt.block_on(async {
                        make_request(&app, "DELETE", "/bench.txt", Bytes::new()).await;
                    })
                },
                criterion::BatchSize::PerIteration,
            )
        });
    }

    group.finish();
}

criterion_group!(benches, bench_request_latency);
criterion_main!(benches);
