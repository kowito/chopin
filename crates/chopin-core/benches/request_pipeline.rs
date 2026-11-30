//! Micro-benchmarks for the HTTP request processing pipeline.
//!
//! Measures the cost of each stage in Chopin's hot path:
//!   1. Request line + header parsing (the real parser)
//!   2. Router lookup (path comparison)
//!   3. Response serialization (status, headers, body)
//!
//! Run:
//!   cargo bench --bench request_pipeline -p chopin-core

use criterion::{Criterion, black_box, criterion_group, criterion_main};

fn bench_request_parsing(c: &mut Criterion) {
    // Exercises the real parser (`chopin_core::parser::parse_request`), so
    // parser changes show up here.
    let cases: [(&str, &[u8]); 2] = [
        (
            "http_request_parse",
            b"GET /plaintext HTTP/1.1\r\nHost: server\r\nAccept: text/plain,text/html;q=0.9,application/xhtml+xml;q=0.9,application/xml;q=0.8,*/*;q=0.7\r\nConnection: keep-alive\r\n\r\n",
        ),
        (
            "http_request_parse_browser",
            b"GET /api/users/42?include=posts HTTP/1.1\r\nHost: example.com\r\nUser-Agent: Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36\r\nAccept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8\r\nAccept-Language: en-US,en;q=0.9\r\nAccept-Encoding: gzip, deflate, br\r\nConnection: keep-alive\r\nCookie: session=abcdef0123456789abcdef0123456789; theme=dark\r\nCache-Control: max-age=0\r\n\r\n",
        ),
    ];
    for (name, req) in cases {
        let mut buf = req.to_vec();
        c.bench_function(name, |b| {
            b.iter(|| {
                let parsed = chopin_core::parser::parse_request(
                    black_box(&mut buf),
                    chopin_core::parser::MAX_REQUEST_SIZE,
                );
                black_box(parsed.map(|(r, n)| (r.header_count, n)).ok())
            })
        });
        // The entry point the event loop uses: a complete request in one
        // read takes the same path plus a check of the (fresh) progress.
        let mut buf = req.to_vec();
        let mut progress = chopin_core::parser::ParseProgress::new();
        c.bench_function(&format!("{name}_resumable"), |b| {
            b.iter(|| {
                let parsed = chopin_core::parser::parse_request_resumable(
                    black_box(&mut buf),
                    chopin_core::parser::MAX_REQUEST_SIZE,
                    &mut progress,
                );
                black_box(parsed.map(|(r, n, v)| (r.header_count, n, v)).ok())
            })
        });
    }
}

fn bench_route_lookup(c: &mut Criterion) {
    let paths: &[&[u8]] = &[b"/json", b"/plaintext", b"/health", b"/not-found"];

    c.bench_function("route_lookup", |b| {
        b.iter(|| {
            for path in black_box(paths) {
                let _matched = *path == b"/json" || *path == b"/plaintext";
                black_box(_matched);
            }
        })
    });
}

fn bench_response_serialization(c: &mut Criterion) {
    c.bench_function("http_response_serialize", |b| {
        b.iter(|| {
            let mut write_buf = [0u8; 1024];
            let mut pos = 0;

            // Status line
            let status_line = b"HTTP/1.1 200 OK\r\n";
            write_buf[pos..pos + status_line.len()].copy_from_slice(status_line);
            pos += status_line.len();

            // Server header
            let server = b"Server: chopin\r\n";
            write_buf[pos..pos + server.len()].copy_from_slice(server);
            pos += server.len();

            // Content-Type
            let ct = b"Content-Type: application/json\r\n";
            write_buf[pos..pos + ct.len()].copy_from_slice(ct);
            pos += ct.len();

            // Body
            let body = b"{\"message\":\"Hello, World!\"}";
            let cl = format!("Content-Length: {}\r\n\r\n", body.len());
            let cl_bytes = cl.as_bytes();
            write_buf[pos..pos + cl_bytes.len()].copy_from_slice(cl_bytes);
            pos += cl_bytes.len();
            write_buf[pos..pos + body.len()].copy_from_slice(body);
            pos += body.len();

            black_box((write_buf, pos))
        })
    });
}

criterion_group!(
    benches,
    bench_request_parsing,
    bench_route_lookup,
    bench_response_serialization
);
criterion_main!(benches);
