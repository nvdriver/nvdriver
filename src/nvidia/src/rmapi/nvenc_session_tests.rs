extern crate std;

use super::*;
use std::vec::Vec;

const GPU: u32 = 0xb300;
const OTHER_GPU: u32 = 0xb400;

/// 1080p30 H.264: 33.3 ms between submissions, encoding starts 1 ms and ends 7.4 ms after one.
const PERIOD: u64 = 33_333_333;
const BASE: u64 = 1_000_000_000;
const LATENCY: u64 = 7_400_000;

fn alloc_params(codec: u32, h: u32, v: u32, version: u32, h_mem: u32) -> AllocParams {
    let mut raw = [0u8; 20];
    for (i, value) in [codec, h, v, version, h_mem].into_iter().enumerate() {
        raw[4 * i..4 * i + 4].copy_from_slice(&value.to_le_bytes());
    }
    AllocParams::parse(&raw)
}

fn table_with(sessions: &[(u32, u32, u32, u32)]) -> Table {
    let mut table: Table = Table::new();
    for &(client, handle, gpu, pid) in sessions {
        let st = table.add(
            client,
            handle,
            gpu,
            pid,
            alloc_params(0, 1920, 1080, 0, 0),
            0,
        );
        assert_eq!(st, status::OK);
    }
    table
}

fn word(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

/// Writes frame `frame` at ring index `index` of a stats buffer.
fn put_frame(buffer: &mut [u8], index: usize, frame: u32, submit: u64, start: u64, end: u64) {
    let r1 = index * 16;
    buffer[r1..r1 + 4].copy_from_slice(&frame.to_le_bytes());
    buffer[r1 + 8..r1 + 16].copy_from_slice(&submit.to_le_bytes());
    let r2 = STATS_REGION_2 + index * 32;
    buffer[r2..r2 + 4].copy_from_slice(&frame.to_le_bytes());
    buffer[r2 + 8..r2 + 16].copy_from_slice(&start.to_le_bytes());
    buffer[r2 + 16..r2 + 20].copy_from_slice(&frame.to_le_bytes());
    buffer[r2 + 24..r2 + 32].copy_from_slice(&end.to_le_bytes());
}

/// Frames `frames` written the way the encoder fills the ring (frame `f` at `(f - 1) % 256`).
fn encode_frames(buffer: &mut [u8], frames: core::ops::RangeInclusive<u32>) {
    for frame in frames {
        let submit = BASE + u64::from(frame) * PERIOD;
        let index = (frame as usize - 1) % STATS_BUFFER_ENTRIES as usize;
        put_frame(
            buffer,
            index,
            frame,
            submit,
            submit + 1_000_000,
            submit + LATENCY,
        );
    }
}

#[test]
fn alloc_params_take_version_1_only_as_version_1() {
    for (raw, version) in [(0, 0), (1, 1), (2, 0), (u32::MAX, 0)] {
        let params = alloc_params(4, 3840, 2160, raw, 0xbeef);
        assert_eq!(params.version, version, "{raw}");
        assert_eq!(params.has_stats_buffer(), version == 1);
        assert_eq!(
            (
                params.codec_type,
                params.h_resolution,
                params.v_resolution,
                params.h_mem
            ),
            (4, 3840, 2160, 0xbeef)
        );
    }
}

#[test]
fn sessions_get_increasing_ids_across_gpus_and_leave_on_free() {
    let mut table = table_with(&[
        (1, 0x10, GPU, 100),
        (2, 0x20, OTHER_GPU, 200),
        (1, 0x11, GPU, 100),
    ]);
    assert_eq!(table.count(GPU), 2);
    assert_eq!(table.count(OTHER_GPU), 1);
    let ids: Vec<_> = [(1, 0x10), (2, 0x20), (1, 0x11)]
        .iter()
        .map(|&(c, h)| table.record(c, h).unwrap().session_id)
        .collect();
    assert_eq!(ids, [1, 2, 3]);
    let record = table.record(2, 0x20).unwrap();
    assert_eq!(
        record,
        Record {
            process_id: 200,
            sub_process_id: 0,
            session_id: 2,
            codec_type: 0,
            h_resolution: 1920,
            v_resolution: 1080,
            average_encode_fps: 0,
            average_encode_latency: 0,
        }
    );
    table.remove(1, 0x10);
    assert_eq!(table.count(GPU), 1);
    assert!(table.record(1, 0x10).is_none());
    // the counter is never reset, and a freed slot does not reorder the list
    assert_eq!(
        table.add(3, 0x30, GPU, 300, alloc_params(1, 1280, 720, 0, 0), 0),
        status::OK
    );
    assert_eq!(table.record(3, 0x30).unwrap().session_id, 4);
    let mut order = Vec::new();
    table.each_in_order(GPU, |s| {
        order.push(s.record.session_id);
        true
    });
    assert_eq!(order, [3, 4]);
    table.remove_client(1);
    assert_eq!(table.count(GPU), 1);
    table.remove_gpu(GPU, |client| client == 3);
    assert_eq!(table.count(GPU), 1);
    table.remove_gpu(GPU, |_| false);
    assert_eq!(table.count(GPU), 0);
    assert_eq!(table.count(OTHER_GPU), 1);
}

#[test]
fn encoder_stats_average_over_the_gpus_sessions() {
    let mut table = table_with(&[
        (1, 0x10, GPU, 1),
        (1, 0x11, GPU, 1),
        (1, 0x12, OTHER_GPU, 1),
    ]);
    let mut params = [0xa5u8; 12];
    assert_eq!(
        table.encoder_stats(GPU, &mut params[..11]),
        status::INVALID_PARAM_STRUCT
    );
    let mut ts = Vec::new();
    for (start, end) in [(100u64, 110u64), (133, 143), (166, 176)] {
        ts.extend_from_slice(&start.to_le_bytes());
        ts.extend_from_slice(&end.to_le_bytes());
    }
    let mut update = [0u8; 32];
    update[0..4].copy_from_slice(&1920u32.to_le_bytes());
    update[4..8].copy_from_slice(&1080u32.to_le_bytes());
    update[8..12].copy_from_slice(&999u32.to_le_bytes());
    update[12..16].copy_from_slice(&29u32.to_le_bytes());
    // the caller's averages, without timestamps
    assert_eq!(table.update_info(1, 0x10, &update, &[]), status::OK);
    // three timestamps behind the legacy control's pointer, as the adapter copied them
    update[16..20].copy_from_slice(&3u32.to_le_bytes());
    update[24..32].copy_from_slice(&0x7000_0000u64.to_le_bytes());
    assert_eq!(table.update_info(1, 0x11, &update, &ts), status::OK);
    assert_eq!(table.encoder_stats(GPU, &mut params), status::OK);
    // (29 + 3e6/76) / 2 and (999 + 10) / 2
    assert_eq!(
        [word(&params, 0), word(&params, 4), word(&params, 8)],
        [2, (29 + 3_000_000 / 76) / 2, (999 + 10) / 2]
    );
    assert_eq!(table.encoder_stats(0xdead, &mut params), status::OK);
    assert_eq!(params, [0; 12]);
}

#[test]
fn update_info_version_0_averages_like_stock() {
    let mut record = Record::default();
    let mut ts = Vec::new();
    for (start, end) in [(100u64, 110u64), (133, 143), (166, 176)] {
        ts.extend_from_slice(&start.to_le_bytes());
        ts.extend_from_slice(&end.to_le_bytes());
    }
    apply_timestamps(&mut record, &ts);
    assert_eq!(
        (record.average_encode_latency, record.average_encode_fps),
        (10, 3_000_000 / 76)
    );
    // a pair that wrapped counts (u64::MAX - start) + end
    let mut wrapped = Vec::new();
    wrapped.extend_from_slice(&(u64::MAX - 5).to_le_bytes());
    wrapped.extend_from_slice(&15u64.to_le_bytes());
    apply_timestamps(&mut record, &wrapped);
    assert_eq!(
        (record.average_encode_latency, record.average_encode_fps),
        (20, 1_000_000 / 20)
    );
    // equal first start and last end: the span takes the wrapped form, u64::MAX
    let mut flat = Vec::new();
    flat.extend_from_slice(&0u64.to_le_bytes());
    flat.extend_from_slice(&0u64.to_le_bytes());
    apply_timestamps(&mut record, &flat);
    assert_eq!(
        (record.average_encode_latency, record.average_encode_fps),
        (0, 0)
    );
    // a span that wraps to 0: the FPS stays
    let mut zero = Vec::new();
    zero.extend_from_slice(&u64::MAX.to_le_bytes());
    zero.extend_from_slice(&0u64.to_le_bytes());
    record.average_encode_fps = 77;
    apply_timestamps(&mut record, &zero);
    assert_eq!(
        (record.average_encode_latency, record.average_encode_fps),
        (0, 77)
    );
}

#[test]
fn update_info_refuses_more_than_60_and_keeps_version_1_statistics() {
    let mut table: Table = Table::new();
    assert_eq!(
        table.add(1, 0x10, GPU, 1, alloc_params(0, 640, 480, 1, 0x99), 9),
        status::OK
    );
    let mut update = [0u8; 32];
    update[0..4].copy_from_slice(&1920u32.to_le_bytes());
    update[4..8].copy_from_slice(&1080u32.to_le_bytes());
    update[8..12].copy_from_slice(&7u32.to_le_bytes());
    update[12..16].copy_from_slice(&30u32.to_le_bytes());
    update[16..20].copy_from_slice(&61u32.to_le_bytes());
    assert_eq!(
        table.update_info(1, 0x10, &update, &[]),
        status::INVALID_ARGUMENT
    );
    assert_eq!(table.record(1, 0x10).unwrap().h_resolution, 640);
    update[16..20].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(table.update_info(1, 0x10, &update, &[]), status::OK);
    let record = table.record(1, 0x10).unwrap();
    assert_eq!(
        (
            record.h_resolution,
            record.v_resolution,
            record.average_encode_fps,
            record.average_encode_latency
        ),
        (1920, 1080, 0, 0)
    );
    assert_eq!(
        table.update_info(1, 0x10, &update[..31], &[]),
        status::INVALID_PARAM_STRUCT
    );
    // a version-0 session with a null timestampBuffer takes the caller's averages, whatever the count
    let mut table = table_with(&[(1, 0x10, GPU, 1)]);
    update[16..20].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(table.update_info(1, 0x10, &update, &[]), status::OK);
    let record = table.record(1, 0x10).unwrap();
    assert_eq!(
        (record.average_encode_latency, record.average_encode_fps),
        (7, 30)
    );
    // fewer timestamps than its count behind a non-null pointer (a kernel caller's, not copied): statistics stay
    let mut table = table_with(&[(1, 0x10, GPU, 1)]);
    update[24..32].copy_from_slice(&0xffff_8000_0000_1000u64.to_le_bytes());
    assert_eq!(table.update_info(1, 0x10, &update, &[0; 16]), status::OK);
    assert_eq!(table.record(1, 0x10).unwrap().average_encode_fps, 0);
    // V2 carries its entries inline from +24: a zero first entry is no null pointer
    let mut v2 = [0u8; 984];
    v2[..24].copy_from_slice(&update[..24]);
    v2[16..20].copy_from_slice(&1u32.to_le_bytes());
    v2[32..40].copy_from_slice(&10u64.to_le_bytes());
    assert_eq!(table.update_info(1, 0x10, &v2, &v2[24..]), status::OK);
    let record = table.record(1, 0x10).unwrap();
    assert_eq!(
        (record.average_encode_latency, record.average_encode_fps),
        (10, 100_000)
    );
}

#[test]
fn session_info_answers_counts_and_records_like_stock() {
    let table = table_with(&[
        (1, 0x10, GPU, 100),
        (2, 0x20, OTHER_GPU, 200),
        (1, 0x11, GPU, 101),
    ]);
    let query = |entries: u32, pointer: u64, table_len: usize| {
        let mut params = [0u8; 16];
        params[0..4].copy_from_slice(&entries.to_le_bytes());
        params[8..16].copy_from_slice(&pointer.to_le_bytes());
        let mut records = std::vec![0xa5u8; table_len];
        let st = table.session_info(GPU, &mut params, &mut records);
        (st, word(&params, 0), records)
    };
    // count only: a null table, whatever the count
    for entries in [0, 1, 512, u32::MAX] {
        let (st, count, _) = query(entries, 0, 0);
        assert_eq!((st, count), (status::OK, 2), "{entries}");
    }
    // records need exactly 512 entries
    let (st, count, records) = query(4, 0x7000, 4 * 32);
    assert_eq!((st, count), (status::INVALID_ARGUMENT, 4));
    assert!(records.iter().all(|&b| b == 0), "the copy is zeroed first");
    let (st, count, records) = query(512, 0x7000, 512 * 32);
    assert_eq!((st, count), (status::OK, 2));
    assert_eq!(
        (0..8).map(|i| word(&records, 4 * i)).collect::<Vec<_>>(),
        [100, 0, 1, 0, 1920, 1080, 0, 0]
    );
    assert_eq!(word(&records, 32), 101);
    assert_eq!(word(&records, 40), 3);
    assert!(records[64..].iter().all(|&b| b == 0));
    // a table shorter than its count (no copy of a kernel caller's table)
    let (st, _, _) = query(512, 0x7000, 0);
    assert_eq!(st, status::INVALID_ARGUMENT);
    // a GPU without sessions: the count, and no record
    let mut params = [0u8; 16];
    params[0..4].copy_from_slice(&512u32.to_le_bytes());
    params[8..16].copy_from_slice(&0x7000u64.to_le_bytes());
    let mut records = std::vec![0xa5u8; 512 * 32];
    assert_eq!(
        table.session_info(0xdead, &mut params, &mut records),
        status::OK
    );
    assert_eq!(word(&params, 0), 0);
    assert!(records.iter().all(|&b| b == 0));
    assert_eq!(
        table.session_info(GPU, &mut params[..15], &mut []),
        status::INVALID_PARAM_STRUCT
    );
}

#[test]
fn session_info_copies_out_at_most_512_records() {
    let mut table: Table = Table::new();
    for handle in 0..513 {
        assert_eq!(
            table.add(1, handle, GPU, 7, alloc_params(0, 1, 1, 0, 0), 0),
            status::OK
        );
    }
    let mut params = [0u8; 16];
    assert_eq!(table.session_info(GPU, &mut params, &mut []), status::OK);
    assert_eq!(word(&params, 0), 513);
    params[0..4].copy_from_slice(&512u32.to_le_bytes());
    params[8..16].copy_from_slice(&0x7000u64.to_le_bytes());
    let mut records = std::vec![0u8; 512 * 32];
    assert_eq!(
        table.session_info(GPU, &mut params, &mut records),
        status::OK
    );
    assert_eq!(word(&params, 0), 512);
    assert_eq!(
        word(&records, 511 * 32 + 8),
        512,
        "the oldest 512, in order"
    );
}

#[test]
fn session_info_v2_has_the_records_inline() {
    let table = table_with(&[(1, 0x10, GPU, 100)]);
    let mut params = std::vec![0xa5u8; SESSION_INFO_V2_PARAMS_BYTES];
    params[0..4].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(table.session_info_v2(GPU, &mut params), status::OK);
    assert_eq!(word(&params, 0), 1);
    assert_eq!(params[4], 0xa5, "a count query leaves the records");
    params[0..4].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(
        table.session_info_v2(GPU, &mut params),
        status::INVALID_ARGUMENT
    );
    params[0..4].copy_from_slice(&512u32.to_le_bytes());
    assert_eq!(table.session_info_v2(GPU, &mut params), status::OK);
    assert_eq!(word(&params, 0), 1);
    assert_eq!(word(&params, 4), 100);
    assert_eq!(word(&params, 12), 1);
    assert!(params[36..].iter().all(|&b| b == 0));
    assert_eq!(
        table.session_info_v2(GPU, &mut params[..SESSION_INFO_V2_PARAMS_BYTES - 1]),
        status::INVALID_PARAM_STRUCT
    );
}

#[test]
fn stats_buffer_pass_measures_a_1080p30_encode() {
    let mut buffer = std::vec![0u8; STATS_BUFFER_BYTES];
    let (mut record, mut cursor) = (Record::default(), StatsCursor::default());
    encode_frames(&mut buffer, 1..=30);
    process_stats_buffer(&mut record, &mut cursor, &buffer);
    // The first pass starts at the oldest entry, the untouched (all-zero) entry 255, which passes
    // every check as frame 0 with no latency, and measures from its start timestamp of 0.
    assert_eq!(
        cursor,
        StatsCursor {
            last_index: 29,
            last_frame_id: 30,
            last_frame_ts: BASE + 30 * PERIOD + LATENCY
        }
    );
    assert_eq!(
        record.average_encode_latency,
        (30 * LATENCY / 31 / 1000) as u32
    );
    assert_eq!(
        record.average_encode_fps,
        (30 * 1_000_000_000 / (BASE + 30 * PERIOD + LATENCY)) as u32
    );
    // one second later: the next 30 frames
    encode_frames(&mut buffer, 31..=60);
    process_stats_buffer(&mut record, &mut cursor, &buffer);
    assert_eq!(record.average_encode_latency, 7400);
    assert_eq!(record.average_encode_fps, 30);
    assert_eq!((cursor.last_index, cursor.last_frame_id), (59, 60));
    // nothing new: the pass resumes after frame 60 and walks the whole ring (the untouched
    // entries pass as frame 0), but the latest end is the cursor's, so no time has elapsed
    process_stats_buffer(&mut record, &mut cursor, &buffer);
    assert_eq!(
        (record.average_encode_fps, record.average_encode_latency),
        (0, 0)
    );
    assert_eq!((cursor.last_index, cursor.last_frame_id), (59, 60));
}

#[test]
fn stats_buffer_pass_finds_the_oldest_entry_of_a_wrapped_ring() {
    let mut buffer = std::vec![0u8; STATS_BUFFER_BYTES];
    let (mut record, mut cursor) = (Record::default(), StatsCursor::default());
    encode_frames(&mut buffer, 1..=300);
    process_stats_buffer(&mut record, &mut cursor, &buffer);
    // oldest is frame 45 at index 44; the pass takes frames 45..=300 and ends at index 43
    assert_eq!((cursor.last_index, cursor.last_frame_id), (43, 300));
    assert_eq!(record.average_encode_latency, 7400);
    let first_start = BASE + 45 * PERIOD + 1_000_000;
    let last_end = BASE + 300 * PERIOD + LATENCY;
    assert_eq!(
        record.average_encode_fps,
        (300 * 1_000_000_000 / (last_end - first_start)) as u32
    );
}

#[test]
fn stats_buffer_pass_skips_inconsistent_entries() {
    let mut buffer = std::vec![0u8; STATS_BUFFER_BYTES];
    let mut cursor = StatsCursor {
        last_index: 9,
        last_frame_id: 10,
        last_frame_ts: BASE,
    };
    let mut record = Record::default();
    encode_frames(&mut buffer, 1..=14);
    // frame 12: the end entry names another frame; frame 13: starts before it was submitted
    let r2 = STATS_REGION_2 + 11 * 32;
    buffer[r2 + 16..r2 + 20].copy_from_slice(&99u32.to_le_bytes());
    let r2 = STATS_REGION_2 + 12 * 32;
    buffer[r2 + 8..r2 + 16].copy_from_slice(&0u64.to_le_bytes());
    process_stats_buffer(&mut record, &mut cursor, &buffer);
    assert_eq!((cursor.last_index, cursor.last_frame_id), (13, 14));
    assert_eq!(record.average_encode_latency, 7400);
    let last_end = BASE + 14 * PERIOD + LATENCY;
    assert_eq!(
        record.average_encode_fps,
        (4 * 1_000_000_000 / (last_end - BASE)) as u32
    );
    // the last end is not after the cursor's: no FPS and no latency, the cursor still moves
    encode_frames(&mut buffer, 15..=15);
    cursor.last_frame_ts = BASE + 15 * PERIOD + LATENCY + 1;
    process_stats_buffer(&mut record, &mut cursor, &buffer);
    assert_eq!(
        (record.average_encode_fps, record.average_encode_latency),
        (0, 0)
    );
    assert_eq!(cursor.last_frame_id, 15);
    // a short buffer is no buffer
    let before = (record, cursor);
    process_stats_buffer(&mut record, &mut cursor, &buffer[..STATS_BUFFER_BYTES - 1]);
    assert_eq!((record, cursor), before);
}

/// One `stats_pass` over `table` that serves `buffer` for every read and records
/// `(client, hMem, memory identity)` of each.
fn pass_with(table: &mut Table, buffer: &[u8]) -> (bool, Vec<(u32, u32, u64)>) {
    let mut reads = Vec::new();
    let mut scratch = std::vec![0u8; STATS_BUFFER_BYTES];
    let armed = table.stats_pass(&mut scratch, |client, h_mem, memory, out| {
        reads.push((client, h_mem, memory));
        out.copy_from_slice(buffer);
        true
    });
    (armed, reads)
}

/// The 1 Hz callback of a GPU is registered by a `_VER_1` session that is the GPU's only one
/// (`nvencsession.c` :172-181) and removed when a `_VER_1` session leaves the list empty
/// (:239-245): a `_VER_1` session joining a `_VER_0` one registers nothing, and a list emptied
/// by a `_VER_0` session keeps the callback.
#[test]
fn the_1hz_callback_follows_stocks_registration_rules() {
    let v1 = alloc_params(0, 1920, 1080, 1, 0x50);
    let v0 = alloc_params(0, 1920, 1080, 0, 0);
    // a _VER_1 session alone registers; its free removes
    let mut table: Table = Table::new();
    assert!(!table.pass_armed());
    assert_eq!(table.add(1, 0x10, GPU, 1, v1, 5), status::OK);
    assert!(table.pass_armed());
    table.remove(1, 0x10);
    assert!(!table.pass_armed());
    // after a _VER_0 session, a _VER_1 one registers nothing
    assert_eq!(table.add(1, 0x11, GPU, 1, v0, 0), status::OK);
    assert_eq!(table.add(1, 0x12, GPU, 1, v1, 5), status::OK);
    assert!(!table.pass_armed());
    table.remove_client(1);
    // _VER_1 then _VER_0; the _VER_0 session freed last leaves the callback registered
    assert_eq!(table.add(1, 0x13, GPU, 1, v1, 5), status::OK);
    assert_eq!(table.add(1, 0x14, GPU, 1, v0, 0), status::OK);
    table.remove(1, 0x13);
    assert!(table.pass_armed());
    table.remove(1, 0x14);
    assert!(
        table.pass_armed(),
        "stock removes it only for a _VER_1 session"
    );
    // a GPU that leaves takes its callback along
    table.remove_gpu(GPU, |_| false);
    assert!(!table.pass_armed());
    // client teardown removes the sessions one at a time
    assert_eq!(table.add(2, 0x20, GPU, 2, v1, 6), status::OK);
    assert_eq!(table.add(2, 0x21, OTHER_GPU, 2, v1, 7), status::OK);
    assert!(table.pass_armed());
    table.remove_client(2);
    assert!(!table.pass_armed());
}

/// A client freed with many sessions settles the callbacks as stock's one-at-a-time destructs
/// do: a GPU whose last removed session is `_VER_1` and whose list is left empty loses its
/// callback, one whose last removed session is `_VER_0` keeps it, and one with another client's
/// session left keeps it.
#[test]
fn a_client_teardown_settles_each_gpus_callback_by_its_last_session() {
    let v1 = alloc_params(0, 1920, 1080, 1, 0x50);
    let v0 = alloc_params(0, 1920, 1080, 0, 0);
    const THIRD_GPU: u32 = 0x300;
    let mut table: Table = Table::new();
    // GPU: _VER_1 first (registers), then many more, the last of them _VER_1
    assert_eq!(table.add(1, 0x100, GPU, 1, v1, 5), status::OK);
    // OTHER_GPU: _VER_1 first (registers), ending with a _VER_0 session
    assert_eq!(table.add(1, 0x200, OTHER_GPU, 1, v1, 6), status::OK);
    // THIRD_GPU: _VER_1 first (registers), and another client's session stays
    assert_eq!(table.add(2, 0x300, THIRD_GPU, 2, v1, 7), status::OK);
    assert_eq!(table.add(1, 0x301, THIRD_GPU, 1, v1, 8), status::OK);
    for i in 0..300u32 {
        let params = if i % 2 == 0 { v0 } else { v1 };
        assert_eq!(table.add(1, 0x1000 + i, GPU, 1, params, 5), status::OK);
        assert_eq!(
            table.add(1, 0x2000 + i, OTHER_GPU, 1, params, 6),
            status::OK
        );
    }
    assert_eq!(table.add(1, 0x3000, GPU, 1, v1, 5), status::OK);
    assert_eq!(table.add(1, 0x3001, OTHER_GPU, 1, v0, 0), status::OK);
    table.remove_client(1);
    assert_eq!(table.count(GPU), 0);
    assert_eq!(table.count(OTHER_GPU), 0);
    assert_eq!(table.count(THIRD_GPU), 1);
    // GPU lost its callback; OTHER_GPU (last removed _VER_0) and THIRD_GPU (session left) keep
    // theirs, so a pass still runs and reads client 2's session on THIRD_GPU
    let (still_armed, reads) = pass_with(&mut table, &std::vec![0u8; STATS_BUFFER_BYTES]);
    assert!(still_armed);
    assert_eq!(reads, std::vec![(2, 0x50, 7)]);
    // THIRD_GPU's last session is _VER_1: freeing it removes that callback; OTHER_GPU's stays
    table.remove_client(2);
    assert!(
        table.pass_armed(),
        "OTHER_GPU's list was emptied by a _VER_0 session"
    );
    table.remove_gpu(OTHER_GPU, |_| false);
    assert!(!table.pass_armed());
}

/// A pass reads every `_VER_1` session of each GPU whose callback runs, in list order, and leaves
/// `_VER_0` sessions and GPUs without a callback alone; two passes a second apart give the
/// second's FPS and latency.
#[test]
fn a_pass_reads_the_version_1_sessions_of_the_armed_gpus() {
    let mut table: Table = Table::new();
    let v1 = |h_mem| alloc_params(0, 1920, 1080, 1, h_mem);
    assert_eq!(table.add(1, 0x10, GPU, 1, v1(0x50), 0x500), status::OK);
    assert_eq!(
        table.add(1, 0x11, GPU, 1, alloc_params(0, 1920, 1080, 0, 0x51), 0),
        status::OK
    );
    assert_eq!(table.add(2, 0x20, GPU, 2, v1(0x60), 0x600), status::OK);
    // OTHER_GPU's first session is _VER_0: its _VER_1 session registers no callback
    assert_eq!(
        table.add(3, 0x30, OTHER_GPU, 3, alloc_params(0, 1, 1, 0, 0), 0),
        status::OK
    );
    assert_eq!(
        table.add(3, 0x31, OTHER_GPU, 3, v1(0x70), 0x700),
        status::OK
    );
    let mut buffer = std::vec![0u8; STATS_BUFFER_BYTES];
    encode_frames(&mut buffer, 1..=30);
    let (armed, reads) = pass_with(&mut table, &buffer);
    assert!(armed);
    assert_eq!(reads, [(1, 0x50, 0x500), (2, 0x60, 0x600)]);
    encode_frames(&mut buffer, 31..=60);
    let _ = pass_with(&mut table, &buffer);
    for handle in [0x10, 0x20] {
        let record = table.record(handle >> 4, handle).unwrap();
        assert_eq!(
            (record.average_encode_fps, record.average_encode_latency),
            (30, 7400),
            "{handle:#x}"
        );
    }
    for (client, handle) in [(1, 0x11), (3, 0x31)] {
        let record = table.record(client, handle).unwrap();
        assert_eq!(
            (record.average_encode_fps, record.average_encode_latency),
            (0, 0)
        );
    }
    let mut stats = [0u8; SESSION_STATS_PARAMS_BYTES];
    assert_eq!(table.encoder_stats(GPU, &mut stats), status::OK);
    assert_eq!(
        [word(&stats, 0), word(&stats, 4), word(&stats, 8)],
        [3, 20, 4933]
    );
    // a failed read leaves the statistics
    let mut scratch = std::vec![0u8; STATS_BUFFER_BYTES];
    assert!(table.stats_pass(&mut scratch, |_, _, _, _| false));
    assert_eq!(table.record(1, 0x10).unwrap().average_encode_fps, 30);
    // without a registered callback a pass reads nothing
    table.remove_gpu(GPU, |_| false);
    let (armed, reads) = pass_with(&mut table, &buffer);
    assert!(!armed);
    assert!(reads.is_empty());
}

/// A `_VER_1` session depends on the very memory object it was made with (`refAddDependant`,
/// :121-123): not on another handle, another client's object or a later object reusing the
/// handle; a `_VER_0` session depends on nothing.
#[test]
fn a_version_1_session_depends_on_its_stats_buffer() {
    let mut table: Table = Table::new();
    assert_eq!(
        table.add(1, 0x10, GPU, 1, alloc_params(0, 1, 1, 1, 0x50), 0x500),
        status::OK
    );
    assert_eq!(
        table.add(1, 0x11, GPU, 1, alloc_params(0, 1, 1, 0, 0x50), 0),
        status::OK
    );
    assert!(table.has_dependants(1, 0x50, 0x500));
    assert!(table.depends_on(1, 0x10, 0x50, 0x500));
    assert!(!table.depends_on(1, 0x11, 0x50, 0x500), "_VER_0");
    assert!(
        !table.depends_on(1, 0x10, 0x50, 0x501),
        "a later object on the handle"
    );
    assert!(!table.depends_on(2, 0x10, 0x50, 0x500), "another client");
    assert!(!table.has_dependants(1, 0x51, 0x500));
    table.remove(1, 0x10);
    assert!(!table.has_dependants(1, 0x50, 0x500));
    assert!(!table.is_empty());
    table.remove(1, 0x11);
    assert!(table.is_empty());
}

/// The session ids along the allocation-order chain, after checking that the chain links both
/// ways, ends at `tail` and holds every occupied slot of the slab.
fn chain(table: &Table) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut prev = None;
    let mut at = table.head;
    while let Some(idx) = at {
        let session = table.sessions.get(idx).expect("a chained slot is occupied");
        assert_eq!(session.prev, prev, "slot {idx} links back");
        ids.push(session.record.session_id);
        prev = Some(idx);
        at = session.next;
    }
    assert_eq!(table.tail, prev);
    assert_eq!(ids.len(), table.sessions.iter().flatten().count());
    ids
}

fn ids_in_order(table: &Table, gpu: u32) -> Vec<u32> {
    let mut ids = Vec::new();
    table.each_in_order(gpu, |s| {
        ids.push(s.record.session_id);
        true
    });
    ids
}

/// The session ids `session_info_v2` writes for `gpu`.
fn listed_ids(table: &Table, gpu: u32) -> Vec<u32> {
    let mut params = std::vec![0u8; SESSION_INFO_V2_PARAMS_BYTES];
    params[0..4].copy_from_slice(&MAX_COPYOUT_ENTRIES.to_le_bytes());
    assert_eq!(table.session_info_v2(gpu, &mut params), status::OK);
    (0..word(&params, 0) as usize)
        .map(|i| word(&params, 4 + i * 32 + 8))
        .collect()
}

#[test]
fn churned_sessions_stay_in_allocation_order_per_gpu() {
    let mut table: Table = Table::new();
    // (client, handle, gpu, session id) of the live sessions, in allocation order
    let mut live: Vec<(u32, u32, u32, u32)> = Vec::new();
    let mut next_id = 1;
    let mut add = |table: &mut Table, live: &mut Vec<_>, handle: u32| {
        let (client, gpu) = (1 + handle % 3, [GPU, OTHER_GPU][(handle / 2 % 2) as usize]);
        assert_eq!(
            table.add(
                client,
                handle,
                gpu,
                7,
                alloc_params(0, 1, 1, handle % 2, 0),
                0
            ),
            status::OK
        );
        live.push((client, handle, gpu, next_id));
        next_id += 1;
    };
    for handle in 0..96 {
        add(&mut table, &mut live, handle);
    }
    let span = table.sessions.len();
    // interleaved frees: every third session, then one client's sessions of one GPU
    for handle in (0..96).step_by(3) {
        let client = 1 + handle % 3;
        table.remove(client, handle);
        live.retain(|&(c, h, _, _)| (c, h) != (client, handle));
    }
    table.remove_gpu(OTHER_GPU, |client| client != 2);
    live.retain(|&(c, _, g, _)| (c, g) != (2, OTHER_GPU));
    table.remove(9, 9);
    for handle in 96..160 {
        add(&mut table, &mut live, handle);
    }
    assert!(
        table.sessions.len() < span + 64,
        "the new sessions reuse freed slots"
    );
    let ids: Vec<u32> = live.iter().map(|s| s.3).collect();
    assert_eq!(chain(&table), ids);
    for gpu in [GPU, OTHER_GPU] {
        let ids: Vec<u32> = live.iter().filter(|s| s.2 == gpu).map(|s| s.3).collect();
        assert_eq!(ids_in_order(&table, gpu), ids);
        assert_eq!(listed_ids(&table, gpu), ids);
        assert_eq!(table.count(gpu), ids.len() as u32);
    }
    for &(client, handle, _, id) in &live {
        assert_eq!(table.record(client, handle).unwrap().session_id, id);
    }
    table.remove_client(1);
    table.remove_client(2);
    table.remove_client(3);
    assert!(chain(&table).is_empty());
    assert_eq!((table.head, table.tail), (None, None));
}

#[test]
fn a_walk_visits_live_sessions_only_at_high_session_counts() {
    let mut table: Table = Table::new();
    for handle in 0..1200 {
        let gpu = if handle % 5 == 4 { OTHER_GPU } else { GPU };
        assert_eq!(
            table.add(1, handle, gpu, 7, alloc_params(0, 1, 1, 0, 0), 0),
            status::OK
        );
    }
    let ids: Vec<u32> = (0..1200).filter(|h| h % 5 != 4).map(|h| h + 1).collect();
    assert_eq!(ids_in_order(&table, GPU), ids);
    assert_eq!(listed_ids(&table, GPU), ids[..512]);
    // free all but every 100th session: the slab keeps its 1200 slots, a walk visits 12
    for handle in (0..1200).filter(|h| h % 100 != 0) {
        table.remove(1, handle);
    }
    assert_eq!(table.sessions.len(), 1200);
    let kept: Vec<u32> = (0..1200).step_by(100).map(|h| h + 1).collect();
    assert_eq!(chain(&table), kept);
    assert_eq!(table.in_order().count(), 12);
    assert_eq!(ids_in_order(&table, GPU), kept);
    assert_eq!(table.count(OTHER_GPU), 0);
    // 600 more fill the freed slots below the old end, and the list keeps allocation order
    for handle in 1200..1800 {
        assert_eq!(
            table.add(1, handle, GPU, 7, alloc_params(0, 1, 1, 0, 0), 0),
            status::OK
        );
    }
    assert_eq!(table.sessions.len(), 1200);
    let ids: Vec<u32> = kept.iter().copied().chain(1201..=1800).collect();
    assert_eq!(chain(&table), ids);
    assert_eq!(ids_in_order(&table, GPU), ids);
    assert_eq!(listed_ids(&table, GPU), ids[..512]);
    assert_eq!(table.count(GPU), 612);
}

/// A pass over churned sessions, and over many, reads each `_VER_1` session of the armed GPUs
/// once: the GPUs in registration order, each GPU's sessions in allocation order.
#[test]
fn a_pass_reads_each_churned_version_1_session_once_in_order() {
    let mut table: Table = Table::new();
    // (client, handle, gpu, version) of the live sessions, in allocation order
    let mut live: Vec<(u32, u32, u32, u32)> = Vec::new();
    let add = |table: &mut Table, live: &mut Vec<_>, handle: u32| {
        let client = 1 + handle % 3;
        let gpu = [OTHER_GPU, GPU][(handle / 2 % 2) as usize];
        // the first session of each GPU is _VER_1, so both callbacks run
        let version = u32::from(handle < 4 || handle % 3 != 1);
        let params = alloc_params(0, 1, 1, version, handle);
        assert_eq!(
            table.add(client, handle, gpu, 7, params, u64::from(handle)),
            status::OK
        );
        live.push((client, handle, gpu, version));
    };
    for handle in 0..96 {
        add(&mut table, &mut live, handle);
    }
    for handle in (4..96).step_by(3) {
        let client = 1 + handle % 3;
        table.remove(client, handle);
        live.retain(|&(c, h, _, _)| (c, h) != (client, handle));
    }
    table.remove_gpu(GPU, |client| client != 2);
    live.retain(|&(c, _, g, _)| (c, g) != (2, GPU));
    for handle in 96..160 {
        add(&mut table, &mut live, handle);
    }
    let expected = |live: &[(u32, u32, u32, u32)]| -> Vec<(u32, u32, u64)> {
        [OTHER_GPU, GPU]
            .iter()
            .flat_map(|&gpu| {
                live.iter()
                    .filter(move |s| s.2 == gpu && s.3 == ALLOC_PARAMS_VER_1)
                    .map(|&(c, h, _, _)| (c, h, u64::from(h)))
            })
            .collect()
    };
    let buffer = std::vec![0u8; STATS_BUFFER_BYTES];
    let (armed, reads) = pass_with(&mut table, &buffer);
    assert!(armed);
    assert!(reads.len() > 64);
    assert_eq!(reads, expected(&live));
    // 600 more on GPU, then all but a few freed: the slab keeps its slots, a pass reads the rest
    for handle in 160..760 {
        add(&mut table, &mut live, handle);
    }
    let (_, reads) = pass_with(&mut table, &buffer);
    assert_eq!(reads, expected(&live));
    let span = table.sessions.len();
    for &(client, handle, _, _) in &live {
        if handle >= 4 && handle % 50 != 0 {
            table.remove(client, handle);
        }
    }
    live.retain(|&(_, h, _, _)| h < 4 || h % 50 == 0);
    assert_eq!(table.sessions.len(), span);
    let (armed, reads) = pass_with(&mut table, &buffer);
    assert!(armed);
    assert_eq!(reads, expected(&live));
    assert_eq!(chain(&table).len(), live.len());
}
