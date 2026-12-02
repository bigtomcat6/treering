use std::time::{Duration, Instant};

use treering_graph::{Commit, Layout, Row};

const BLOCKS: usize = 10_000;
const COMMITS: usize = BLOCKS * 10;
const PAGE_SIZE: usize = 1_000;
const WARMUPS: usize = 2;
const ITERATIONS: usize = 10;
const TARGET_MEDIAN: Duration = Duration::from_millis(250);

fn build_commits() -> Vec<Commit<usize>> {
    let mut commits = Vec::with_capacity(COMMITS);
    for block in 0..BLOCKS {
        for offset in 0..10 {
            let base = 10 * block;
            let mut parents = match offset {
                0 => vec![base + 1, base + 2, base + 3],
                1 => vec![base + 4, base + 5],
                2 => vec![base + 6],
                3 => vec![base + 7],
                4..=7 => vec![base + 8],
                8 => vec![base + 9],
                9 if block + 1 < BLOCKS => vec![10 * (block + 1)],
                9 => Vec::new(),
                _ => unreachable!(),
            };
            if offset == 3 && block % 8 == 0 && block + 31 < BLOCKS {
                parents.push(10 * (block + 31) + 7);
            }
            commits.push(Commit {
                id: base + offset,
                parents,
            });
        }
    }
    commits
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stats {
    rows: usize,
    segments: usize,
    width: usize,
}

fn add_row(stats: &mut Stats, row: &Row<usize>) {
    stats.rows += 1;
    stats.segments += row.segments.len();
    stats.width = stats.width.max(row.node_column + 1);
    for segment in &row.segments {
        stats.width = stats.width.max(segment.start_column + 1);
        stats.width = stats.width.max(segment.end_column + 1);
    }
}

fn row_stats(rows: &[Row<usize>]) -> Stats {
    let mut stats = Stats {
        rows: 0,
        segments: 0,
        width: 0,
    };
    for row in rows {
        add_row(&mut stats, row);
    }
    stats
}

fn page_stats(pages: &[Vec<Row<usize>>]) -> Stats {
    let mut stats = Stats {
        rows: 0,
        segments: 0,
        width: 0,
    };
    for page in pages {
        for row in page {
            add_row(&mut stats, row);
        }
    }
    stats
}

fn timed<T>(mut operation: impl FnMut() -> T) -> (Duration, T) {
    let start = Instant::now();
    let output = operation();
    let elapsed = start.elapsed();
    (elapsed, output)
}

fn median(mut samples: Vec<Duration>) -> Duration {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let middle = samples.len() / 2;
    if samples.len().is_multiple_of(2) {
        samples[middle - 1] + (samples[middle] - samples[middle - 1]) / 2
    } else {
        samples[middle]
    }
}

fn median_sanity_check() {
    let ten_samples: Vec<Duration> = (1..=10).map(Duration::from_millis).collect();
    assert_eq!(median(ten_samples), Duration::from_micros(5_500));
    assert_eq!(
        median(vec![Duration::from_millis(3)]),
        Duration::from_millis(3)
    );
    assert_eq!(
        median(vec![Duration::from_millis(1), Duration::from_millis(9)]),
        Duration::from_millis(5)
    );
}

fn one_append(commits: &[Commit<usize>]) -> Vec<Row<usize>> {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    layout.append(commits).unwrap()
}

fn paged_append(commits: &[Commit<usize>]) -> Vec<Vec<Row<usize>>> {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let mut pages = Vec::with_capacity(commits.len().div_ceil(PAGE_SIZE));
    for page in commits.chunks(PAGE_SIZE) {
        pages.push(layout.append(page).unwrap());
    }
    pages
}

fn bench_one_append(commits: &[Commit<usize>]) -> (Duration, Stats) {
    for _ in 0..WARMUPS {
        drop(one_append(commits));
    }
    let mut samples = Vec::with_capacity(ITERATIONS);
    let mut last_stats = None;
    for _ in 0..ITERATIONS {
        let (elapsed, rows) = timed(|| one_append(commits));
        let stats = row_stats(&rows);
        if let Some(previous) = last_stats {
            assert_eq!(stats, previous);
        }
        last_stats = Some(stats);
        samples.push(elapsed);
        drop(rows);
    }
    (median(samples), last_stats.unwrap())
}

fn bench_paged_append(commits: &[Commit<usize>]) -> (Duration, Stats) {
    for _ in 0..WARMUPS {
        drop(paged_append(commits));
    }
    let mut samples = Vec::with_capacity(ITERATIONS);
    let mut last_stats = None;
    for _ in 0..ITERATIONS {
        let (elapsed, pages) = timed(|| paged_append(commits));
        let stats = page_stats(&pages);
        if let Some(previous) = last_stats {
            assert_eq!(stats, previous);
        }
        last_stats = Some(stats);
        samples.push(elapsed);
        drop(pages);
    }
    (median(samples), last_stats.unwrap())
}

fn main() {
    median_sanity_check();
    let commits = build_commits();
    assert_eq!(commits.len(), COMMITS);
    assert!(commits.iter().all(|commit| commit.id < COMMITS));
    assert!(commits
        .iter()
        .all(|commit| commit.parents.iter().all(|parent| *parent > commit.id)));

    println!(
        "mixed_history_100k: os={} arch={} profiles=release/bench samples={ITERATIONS} warmups={WARMUPS} target_median_ms={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        TARGET_MEDIAN.as_millis()
    );

    let (one_time, one_stats) = bench_one_append(&commits);
    let (paged_time, paged_stats) = bench_paged_append(&commits);
    assert_eq!(one_stats, paged_stats);

    println!(
        "one_append: rows={} segments={} peak_width={} median={:.3} ms target_met={}",
        one_stats.rows,
        one_stats.segments,
        one_stats.width,
        one_time.as_secs_f64() * 1_000.0,
        one_time <= TARGET_MEDIAN
    );
    println!(
        "1000_row_pages: rows={} segments={} peak_width={} median={:.3} ms target_met={}",
        paged_stats.rows,
        paged_stats.segments,
        paged_stats.width,
        paged_time.as_secs_f64() * 1_000.0,
        paged_time <= TARGET_MEDIAN
    );
    println!(
        "performance_target: median<=250ms per case -> {}",
        if one_time <= TARGET_MEDIAN && paged_time <= TARGET_MEDIAN {
            "pass"
        } else {
            "fail"
        }
    );
    println!("median_sanity: 1..10ms -> 5.500 ms; pass");
}
