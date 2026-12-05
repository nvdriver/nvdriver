extern crate std;
use super::*;
use crate::gpu::wpr_blob::tests::sha256;
use std::{collections::BTreeMap, format, string::String, string::ToString, vec, vec::Vec};

/// Framebuffer address of the surface on the traced V100.
const SURFACE: u64 = 0x7_fdb9_8000;
const SURFACE_MODEL_BYTES: usize = 0x1_0700;

/// (pass, message position, message number, flags, status, checksum error, class byte).
type Reply = (u32, u32, u16, u8, u8, u16, u8);

struct Model {
    registers: BTreeMap<u32, u32>,
    surface: Vec<u8>,
    trace: Vec<String>,
    checks: Vec<u32>,
    replies: Vec<Reply>,
    passes: u32,
    gp104: bool,
    gp104_commands: Vec<(u32, Vec<u8>)>,
    binding_checks: usize,
    stale_binding_at: Option<usize>,
    skip_gp104_writeback: bool,
}

impl Model {
    fn new(tail: u32) -> Self {
        Self {
            registers: [(MSGQ_TAIL, tail), (MSGQ_HEAD, tail), (LPQ_HEAD, 0)].into(),
            surface: vec![0; SURFACE_MODEL_BYTES],
            trace: Vec::new(),
            checks: Vec::new(),
            replies: Vec::new(),
            passes: 0,
            gp104: false,
            gp104_commands: Vec::new(),
            binding_checks: 0,
            stale_binding_at: None,
            skip_gp104_writeback: false,
        }
    }

    fn element(&self, index: u32) -> &[u8] {
        let start = (LPQ_OFFSET + index * COMMAND_ELEMENT) as usize;
        &self.surface[start..start + COMMAND_ELEMENT as usize]
    }
}

fn init_message(fields: &BTreeMap<String, u32>) -> [u8; MESSAGE_ELEMENT as usize] {
    let get = |name: &str, default: u32| fields.get(name).copied().unwrap_or(default);
    let mut message = [0u8; MESSAGE_ELEMENT as usize];
    message[0] = get("unit", 0xf) as u8;
    message[1] = 0x3c;
    message[6] = get("kind", 0) as u8;
    message[0x20..0x22].copy_from_slice(&(get("offset", 0x100) as u16).to_le_bytes());
    message[0x22..0x24].copy_from_slice(&(get("size", 0x200) as u16).to_le_bytes());
    message[0x24..0x26].copy_from_slice(&(get("falcon", 0x1234) as u16).to_le_bytes());
    message[0x26] = get("status", 0) as u8;
    message
}

/// The reply element the oracle harness writes (its `fbq_message`).
fn reply_message(sequence: u8, reply: Reply) -> [u8; MESSAGE_ELEMENT as usize] {
    let (_, _, number, flags, _, bad, class) = reply;
    let mut message = [0u8; MESSAGE_ELEMENT as usize];
    message[0] = 0x0f;
    message[1] = 0x18;
    message[3] = sequence;
    message[5] = 0x0f;
    message[6] = class;
    message[0x14] = sequence;
    message[0x15] = flags;
    message[0xa..0xc].copy_from_slice(&0x14u16.to_le_bytes());
    message[0xc..0xe].copy_from_slice(&number.to_le_bytes());
    let total = message[..0x18]
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |sum, word| {
            sum.wrapping_add(u16::from_le_bytes(*word))
        });
    message[0xe..0x10].copy_from_slice(&bad.wrapping_sub(total).to_le_bytes());
    message
}

impl Io for Model {
    type Timeout = ();

    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        let value = *self
            .registers
            .get(&offset)
            .unwrap_or_else(|| panic!("unexpected read {offset:#x}"));
        self.trace.push(format!("r:{offset:x}:{value:x}"));
        Ok(value)
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.trace.push(format!("w:{offset:x}:{value:x}"));
        self.registers.insert(offset, value);
        Ok(())
    }

    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.trace.push(format!(
            "l:{:x}+{:x}",
            SURFACE + u64::from(offset),
            out.len()
        ));
        out.copy_from_slice(&self.surface[offset as usize..offset as usize + out.len()]);
        Ok(())
    }

    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.trace.push(format!(
            "c:{:x}+{:x}:{}",
            SURFACE + u64::from(offset),
            bytes.len(),
            &sha256(bytes)[..16]
        ));
        self.surface[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        if self.gp104 {
            let from = REQUEST_OFFSET as usize;
            self.gp104_commands
                .push((offset, bytes[from..from + ACR_REQUEST_BYTES].to_vec()));
        }
        Ok(())
    }

    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.trace.push("kb:3".to_string());
        Ok(())
    }

    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.trace.push("ts:0:0".to_string());
        Ok(())
    }

    fn timeout_check(&mut self, _: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        let status = if self.checks.is_empty() {
            0
        } else {
            self.checks.remove(0)
        };
        self.trace.push(format!("tc:{line:x}:{status:x}"));
        Ok(NvStatus(status))
    }

    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        self.trace.push("irq".to_string());
        self.passes += 1;
        let Some(reply) = self
            .replies
            .iter()
            .copied()
            .find(|reply| reply.0 == self.passes)
        else {
            return Ok(false);
        };
        let start = if self.gp104 {
            let offset = self.gp104_commands.last().unwrap().0;
            let bank = if offset < LPQ_OFFSET { 0 } else { 4 };
            let head = self.registers[&(GP104_COMMAND_HEAD + bank)];
            self.registers.insert(GP104_COMMAND_TAIL + bank, head);
            offset as usize
        } else {
            let index = (self.registers[&LPQ_HEAD] + ELEMENTS - 1) % ELEMENTS;
            (LPQ_OFFSET + index * COMMAND_ELEMENT) as usize
        };
        let sequence = self.surface[start + 0xb];
        if !self.skip_gp104_writeback {
            self.surface[start + 0x18] = 0;
            self.surface[start + 0x19] = reply.4;
            self.surface[start + 0x24] = 0x77;
        }
        let message = (MSGQ_OFFSET + reply.1 * MESSAGE_ELEMENT) as usize;
        self.surface[message..message + MESSAGE_ELEMENT as usize]
            .copy_from_slice(&reply_message(sequence, reply));
        self.registers.insert(MSGQ_HEAD, (reply.1 + 1) % ELEMENTS);
        Ok(true)
    }

    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.trace.push("n:2d".to_string());
        Ok(())
    }

    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.trace.push(format!("gs:{}", u32::from(begin)));
        Ok(())
    }

    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        // The manager reads 0x10ac08 once per registered Falcon it passes:
        // FECS, GPCCS, NVDEC, PMU, SEC2.
        let reads = match falcon {
            FALCON_FECS => 1,
            FALCON_GPCCS => 2,
            FALCON_SEC2 => 5,
            _ => return Ok(None),
        };
        for _ in 0..reads {
            self.trace.push("r:10ac08:0".to_string());
        }
        Ok(Some(false))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(&text[2 * index..2 * index + 2], 16).unwrap())
        .collect()
}

#[test]
fn traced_layout_and_request_bytes() {
    // BAR2 extents of the traced run: the surface is mapped at BAR2 0x8000,
    // commands are 2,048-byte copies starting at 0x10200 (LPQ element 0) and
    // messages 64-byte copies starting at 0x18240 (MSGQ element 1; the INIT
    // message is the 60-byte copy at 0x18200).
    const BAR2_BASE: u32 = 0x8000;
    assert_eq!(BAR2_BASE + LPQ_OFFSET, 0x1_0200);
    assert_eq!(BAR2_BASE + MSGQ_OFFSET, 0x1_8200);
    assert_eq!(BAR2_BASE + LPQ_OFFSET + REQUEST_OFFSET, 0x1_0214);
    assert_eq!(BAR2_BASE + BUILD_FIELDS[0], 0x1_8624);
    let request = bootstrap_request(FALCON_SEC2, true);
    let (element, heap) = command_element(1, 0x100, 2, &request).unwrap();
    assert_eq!(heap, 0x2c);
    let expected = [
        "01000000",
        "2c00",
        "0001",
        "0a0c0102",
        "00000000",
        "14010000",
        "000a0200",
        "00000000",
        "0000000000000000",
        "07000000",
        "01000000",
    ]
    .concat();
    assert_eq!(hex(&element[..0x2c]), expected);
    assert!(element[0x2c..].iter().all(|byte| *byte == 0));
    assert_eq!(&hex(&region_request(1, 0))[..8], "000a0000");
    assert!(command_element(0, 0, 1, &[0; 0x7ec]).is_none());
}

#[test]
fn message_element_checks() {
    let message = reply_message(3, (1, 1, 7, 2, 0, 0, 4));
    let parsed = MessageElement::parse(&message);
    assert!(parsed.is_reply && parsed.checksum_ok);
    assert_eq!(
        (parsed.sequence, parsed.flags, parsed.number, parsed.length),
        (3, 2, 7, 0x14)
    );
    let parsed = MessageElement::parse(&reply_message(3, (1, 1, 7, 0, 0, 1, 0)));
    assert!(!parsed.is_reply && !parsed.checksum_ok);
}

#[test]
fn refusals_do_not_guess() {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    assert_eq!(transport.receive_init(&mut model), Err(INVALID_STATE));
    // An event message (not a reply) is refused after its element was consumed.
    model.replies = vec![(1, 1, 1, 0, 0, 0, 0)];
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Err(NOT_SUPPORTED)
    );
    // The callback and no-wait forms.
    let mut request = [0u8; 0x18];
    request[0] = 2;
    assert_eq!(
        Transport::default().execute(&mut model, &mut request),
        Ok(NOT_READY)
    );
}

fn fields(text: &str) -> BTreeMap<String, String> {
    text.split_whitespace()
        .map(|item| {
            let (key, value) = item.split_once('=').unwrap();
            (key.to_string(), value.to_string())
        })
        .collect()
}

fn ready() -> (Model, Transport) {
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.trace.clear();
    (model, transport)
}

#[test]
#[ignore = "requires the original-instruction oracle (tools/check_gpu_pmu_fbq_binary.py)"]
fn transport_matches_the_original_instruction_oracle() {
    let path = std::env::var_os("NV_RS_PMU_FBQ_ORACLE").expect("run the oracle harness first");
    let oracle = std::fs::read_to_string(path).unwrap();
    let (mut scenario, mut state) = (String::new(), None::<(Model, Transport)>);
    let (mut counts, mut failed, mut timed_out) = (BTreeMap::new(), 0, 0);
    for (number, row) in oracle.lines().enumerate() {
        let columns: Vec<&str> = row.split('|').collect();
        assert_eq!(columns.len(), 5, "row {number}");
        let (kind, label, extra) = (columns[0], fields(columns[1]), fields(columns[3]));
        let expected = u32::from_str_radix(columns[2], 16).unwrap();
        let context = format!("row {number}: {}", columns[1]);
        *counts.entry(kind.to_string()).or_insert(0) += 1;
        failed += usize::from(expected != 0);
        if kind == "I" {
            let numeric: BTreeMap<String, u32> = label
                .iter()
                .map(|(key, value)| (key.clone(), u32::from_str_radix(value, 16).unwrap()))
                .collect();
            let mut model = Model::new(numeric["tail"]);
            let at = (MSGQ_OFFSET + numeric["tail"] * MESSAGE_ELEMENT) as usize;
            model.surface[at..at + MESSAGE_ELEMENT as usize]
                .copy_from_slice(&init_message(&numeric));
            let mut transport = Transport::default();
            let status = transport.receive_init(&mut model).unwrap();
            assert_eq!(status.0, expected, "{context}");
            assert_eq!(model.trace.join(" "), columns[4], "{context}");
            assert_eq!(
                format!("{:x}", u32::from(transport.is_ready())),
                extra["ready"]
            );
            assert_eq!(
                format!("{:x}", transport.falcon_value()),
                extra["value"],
                "{context}"
            );
            continue;
        }
        if label["s"] != scenario {
            scenario = label["s"].clone();
            state = Some(if scenario == "11" {
                (Model::new(0), Transport::default())
            } else {
                ready()
            });
        }
        let (model, transport) = state.as_mut().unwrap();
        model.trace.clear();
        model.passes = 0;
        model.replies = label["replies"]
            .split(',')
            .filter(|item| *item != "-")
            .map(|item| {
                let values: Vec<u32> = item
                    .split(':')
                    .map(|value| u32::from_str_radix(value, 16).unwrap())
                    .collect();
                // The pass and position are printed in decimal by the harness.
                let decimal: Vec<u32> = item
                    .split(':')
                    .take(2)
                    .map(|value| value.parse().unwrap())
                    .collect();
                (
                    decimal[0],
                    decimal[1],
                    values[2] as u16,
                    values[3] as u8,
                    values[4] as u8,
                    values[5] as u16,
                    values[6] as u8,
                )
            })
            .collect();
        model.checks = label["checks"]
            .split(',')
            .filter(|item| *item != "-")
            .map(|value| u32::from_str_radix(value, 16).unwrap())
            .collect();
        timed_out += usize::from(model.checks.contains(&0x65));
        let head = model.registers[&LPQ_HEAD];
        let status = if kind == "R" {
            let falcon = u32::from_str_radix(&label["falcon"], 16).unwrap();
            let flags = u32::from_str_radix(&label["flags"], 16).unwrap();
            let status = transport
                .falcon_request(model, falcon, flags, (1, 0))
                .unwrap();
            assert_eq!(
                format!("{:x}", u32::from(transport.region_sent())),
                extra["a37d"],
                "{context}"
            );
            status
        } else {
            let mut request = unhex(&label["rpc"]);
            let status = transport.execute(model, &mut request).unwrap();
            assert_eq!(hex(&request), extra["after"], "{context}");
            status
        };
        assert_eq!(status.0, expected, "{context}");
        assert_eq!(model.trace.join(" "), columns[4], "{context}");
        let posted = (model.registers[&LPQ_HEAD] + ELEMENTS - head) % ELEMENTS;
        let elements: Vec<&[u8]> = (0..posted)
            .map(|index| model.element((head + index) % ELEMENTS))
            .collect();
        let digests: Vec<String> = elements
            .iter()
            .map(|element| sha256(element)[..16].to_string())
            .collect();
        let digests = if digests.is_empty() {
            "-".to_string()
        } else {
            digests.join(",")
        };
        assert_eq!(digests, extra["sha"], "{context}");
        if let Some(prefixes) = extra.get("elements").filter(|value| *value != "-") {
            let ours: Vec<String> = elements
                .iter()
                .map(|element| hex(&element[..0x40]))
                .collect();
            assert_eq!(&ours.join(","), prefixes, "{context}");
        }
    }
    assert!(
        counts["I"] >= 13 && counts["R"] >= 18 && counts["P"] >= 25,
        "{counts:?}"
    );
    assert!(failed >= 15 && timed_out >= 2, "{failed} {timed_out}");
}

/// Head and tail register accesses of one traced exchange, in order.
fn queue_accesses(lines: &[&str], first: usize, last: usize) -> Vec<String> {
    lines[first - 1..last]
        .iter()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            let offset = u32::from_str_radix(parts[1], 16).unwrap();
            [LPQ_HEAD, MSGQ_HEAD, MSGQ_TAIL].contains(&offset).then(|| {
                format!(
                    "{}:{offset:x}:{}",
                    parts[0].to_lowercase(),
                    parts[2].trim_start_matches("0x")
                )
            })
        })
        .collect()
}

#[test]
#[ignore = "requires the physical transcript target/trace/b3-bar0.txt"]
fn exchanges_reproduce_the_traced_queue_register_sequences() {
    let path = std::env::var_os("NV_RS_B3_BAR0_TRANSCRIPT").expect("the BAR0 transcript");
    let transcript = std::fs::read_to_string(path).unwrap();
    let lines: Vec<&str> = transcript.lines().collect();
    // INIT (147607-147608), then the first command (147609-147612).  Its
    // reply and the second command: 147657-147665 and 147704-147707.  The
    // PMU's interrupt entry adds a head and tail read after its IRQSCLR
    // write (147667-147668, 147624-147625), which is outside this module.
    let mut model = Model::new(0);
    let mut transport = Transport::default();
    model.surface[MSGQ_OFFSET as usize..][..MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    model.registers.insert(MSGQ_HEAD, 1);
    model.replies = vec![(2, 1, 1, 0, 0, 0, 4)];
    let mut request = [0u8; 0x14];
    request[1] = 3;
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Ok(NvStatus::OK)
    );
    model.passes = 0;
    model.replies = vec![(1, 2, 2, 0, 0, 0, 4)];
    assert_eq!(
        transport.execute(&mut model, &mut request),
        Ok(NvStatus::OK)
    );
    let ours: Vec<String> = model
        .trace
        .iter()
        .filter(|token| token.starts_with("r:10a") || token.starts_with("w:10a"))
        .cloned()
        .collect();
    let mut expected = queue_accesses(&lines, 147_607, 147_612);
    // First interrupt entry after the command: queue empty (147621-147622).
    expected.extend(queue_accesses(&lines, 147_657, 147_665));
    expected.extend(queue_accesses(&lines, 147_704, 147_707));
    expected.extend(queue_accesses(&lines, 147_780, 147_788));
    assert_eq!(ours, expected);
    // Every later head write of the transcript advances by one modulo 16, as
    // `execute` does, and every tail write likewise.
    for register in [LPQ_HEAD, MSGQ_TAIL] {
        let writes: Vec<u32> = lines[147_456..164_712]
            .iter()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split_whitespace().collect();
                (parts[0] == "W" && u32::from_str_radix(parts[1], 16) == Ok(register))
                    .then(|| u32::from_str_radix(parts[2].trim_start_matches("0x"), 16).unwrap())
            })
            .collect();
        assert!(writes.len() > 100, "{register:#x}: {}", writes.len());
        assert_eq!(writes[0], 1);
        assert!(writes
            .windows(2)
            .all(|pair| pair[1] == (pair[0] + 1) % ELEMENTS));
    }
}

/// A PMU that always has one more acceptable event: head never equals tail.
struct Flood {
    tail: u32,
    events: u32,
    accesses: u32,
}

impl Io for Flood {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.accesses += 1;
        Ok(match offset {
            MSGQ_HEAD => (self.tail + 1) % ELEMENTS,
            MSGQ_TAIL => self.tail,
            other => panic!("unexpected read {other:#x}"),
        })
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        assert_eq!(offset, MSGQ_TAIL);
        self.tail = value;
        Ok(())
    }
    fn surface_read(&mut self, _offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        // Unit 1, 8 bytes, length 4: an event no table entry handles.
        out.fill(0);
        out[0] = 1;
        out[1] = 8;
        out[0xa] = 4;
        Ok(())
    }
    fn surface_write(&mut self, _: u32, _: &[u8]) -> Result<(), NvStatus> {
        panic!("nothing is posted")
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        panic!("nothing is posted")
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), _: u32) -> Result<NvStatus, NvStatus> {
        Ok(NvStatus::OK)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        Ok(true)
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        Ok(())
    }
    fn falcon_lookup(&mut self, _: u32) -> Result<Option<bool>, NvStatus> {
        Ok(None)
    }
    fn event_time(&mut self) -> Result<u32, NvStatus> {
        Ok(0)
    }
    fn event(
        &mut self,
        _: Option<&'static pmu_events::Handler>,
        _: &[u8; MESSAGE_ELEMENT as usize],
    ) -> Result<NvStatus, NvStatus> {
        self.events += 1;
        Ok(NvStatus::OK)
    }
}

#[test]
fn a_queue_that_never_empties_ends_the_call() {
    let mut flood = Flood {
        tail: 3,
        events: 0,
        accesses: 0,
    };
    let mut transport = Transport::default();
    let mut reply = [0u8; 0x18];
    assert_eq!(
        transport.receive(&mut flood, &mut reply),
        Err(INVALID_STATE)
    );
    // Twice the queue, each taken as the original takes it, then the refusal
    // after the two reads that showed one more.
    assert_eq!(flood.events, RECEIVE_LIMIT);
    assert_eq!(flood.tail, (3 + RECEIVE_LIMIT) % ELEMENTS);
    assert_eq!(flood.accesses, RECEIVE_LIMIT * 5 + 2);
    // The next call starts a new count.
    assert_eq!(
        transport.receive(&mut flood, &mut reply),
        Err(INVALID_STATE)
    );
    assert_eq!(flood.events, 2 * RECEIVE_LIMIT);
}

#[test]
fn a_reply_for_a_longer_request_is_refused_not_indexed() {
    // A request of 0x18 bytes is pending and its reply arrives while a
    // caller receives with a shorter buffer.
    let (mut model, mut transport) = ready();
    transport.pending = Some(Pending {
        queue: Queue::Low,
        sequence: 5,
        index: 0,
        heap_offset: 0,
        bytes: 0x18,
        done: false,
    });
    let tail = model.registers[&MSGQ_TAIL];
    let message = (MSGQ_OFFSET + tail * MESSAGE_ELEMENT) as usize;
    model.surface[message..message + MESSAGE_ELEMENT as usize]
        .copy_from_slice(&reply_message(5, (1, tail, 2, 0, 0, 0, 4)));
    model.registers.insert(MSGQ_HEAD, (tail + 1) % ELEMENTS);
    let mut short = [0u8; 0x14];
    assert_eq!(
        transport.receive(&mut model, &mut short),
        Err(INVALID_STATE)
    );
}

/// Fails the interrupt query of the wait.
struct Broken(Model);
impl Io for Broken {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.0.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.0.write32(offset, value)
    }
    fn surface_read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), NvStatus> {
        self.0.surface_read(offset, out)
    }
    fn surface_write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NvStatus> {
        self.0.surface_write(offset, bytes)
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        self.0.bus_flush()
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.0.timeout_start()
    }
    fn timeout_check(&mut self, timeout: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.0.timeout_check(timeout, line)
    }
    fn interrupt_pass(&mut self) -> Result<bool, NvStatus> {
        Err(NvStatus(0x999))
    }
    fn init_done(&mut self) -> Result<(), NvStatus> {
        self.0.init_done()
    }
    fn gpu_section(&mut self, begin: bool) -> Result<(), NvStatus> {
        self.0.gpu_section(begin)
    }
    fn falcon_lookup(&mut self, falcon: u32) -> Result<Option<bool>, NvStatus> {
        self.0.falcon_lookup(falcon)
    }
}

#[test]
fn a_failed_wait_leaves_no_pending_request() {
    let (model, mut transport) = ready();
    let mut broken = Broken(model);
    let mut request = bootstrap_request(FALCON_FECS, true);
    assert_eq!(
        transport.execute(&mut broken, &mut request),
        Err(NvStatus(0x999))
    );
    assert_eq!(transport.pending, None);
}

use crate::gpu::gp104_pmu::{self, Bootstrap, Firmware, OwnedFbq, Stage};

impl OwnedFbq for Model {
    fn verify_binding(&mut self, _: Firmware, bytes: u32) -> Result<(), NvStatus> {
        self.binding_checks += 1;
        if !self.gp104
            || bytes != gp104_pmu::SURFACE_BYTES
            || self.stale_binding_at == Some(self.binding_checks)
        {
            return Err(INVALID_STATE);
        }
        Ok(())
    }
}

fn gp104_model() -> Model {
    let mut model = Model::new(0);
    model.gp104 = true;
    model.registers.extend([
        (MSGQ_HEAD, 1),
        (GP104_COMMAND_HEAD, 0),
        (GP104_COMMAND_HEAD + 4, 0),
        (GP104_COMMAND_TAIL, 0),
        (GP104_COMMAND_TAIL + 4, 0),
        (gp104_pmu::PMU_CPUCTL, gp104_pmu::STOCK_PMU_CPUCTL),
        (gp104_pmu::PMU_HWCFG, gp104_pmu::STOCK_PMU_HWCFG),
    ]);
    model.surface[MSGQ_OFFSET as usize..MSGQ_OFFSET as usize + MESSAGE_ELEMENT as usize]
        .copy_from_slice(&init_message(&BTreeMap::new()));
    model.replies = (1..=3).map(|i| (i, i, i as u16, 0, 0, 0, 4)).collect();
    model
}

// Exact 60 bytes reconstructed from stock 580.178.04 P104 BAR3 reads.
const GP104_STOCK_INIT: &str = concat!(
    "0f3c0000000f00000000380000003bd1",
    "0053596a000000000000000000000000",
    "00000008241c00000102000000000000",
    "000000000000000000000000",
);

#[test]
fn gp104_stock_init_accepts_zero_based_command_heap() {
    let mut model = gp104_model();
    let message = unhex(GP104_STOCK_INIT);
    model.surface[MSGQ_OFFSET as usize..MSGQ_OFFSET as usize + INIT_MESSAGE_BYTES]
        .copy_from_slice(&message);
    let mut transport = Transport::for_gp104();
    assert_eq!(transport.receive_init(&mut model), Ok(NvStatus::OK));
    assert!(transport.is_ready());
    assert_eq!(transport.falcon_value(), 0x1c24);
    let memory = transport.memory.as_mut().unwrap();
    assert_eq!(memory.largest_free_bytes(), 0x800);
    assert_eq!(memory.allocate(32), Allocation::Allocated { offset: 0 });
    assert!(memory.contains_command(0, 32));
    assert_eq!(memory.release(0), Ok(()));
    assert_eq!(model.registers[&MSGQ_TAIL], 1);
    assert_eq!(
        model
            .trace
            .iter()
            .filter(|entry| entry.starts_with("w:"))
            .count(),
        1
    );
    assert!(model.gp104_commands.is_empty());
}

#[test]
fn gp104_stock_init_rejects_bad_heap_or_stale_queue_without_ack() {
    for (offset, value, head, tail) in [
        (1, 0x40, 1, 0),    // Wrong element size.
        (0x20, 1, 1, 0),    // Unaligned heap base.
        (0x22, 1, 1, 0),    // Unaligned heap length.
        (0x23, 0, 1, 0),    // Empty heap.
        (0x23, 0x20, 1, 0), // Larger than the command allocator supports.
        (0x26, 1, 1, 0),    // Firmware error.
        (1, 0x3c, 0, 0),    // No fresh reply.
        (1, 0x3c, 1, 1),    // Reply already consumed.
    ] {
        let mut model = gp104_model();
        let mut message = unhex(GP104_STOCK_INIT);
        message[offset] = value;
        model.surface[MSGQ_OFFSET as usize..MSGQ_OFFSET as usize + INIT_MESSAGE_BYTES]
            .copy_from_slice(&message);
        model
            .registers
            .extend([(MSGQ_HEAD, head), (MSGQ_TAIL, tail)]);
        let mut transport = Transport::for_gp104();
        let result = transport.receive_init(&mut model);
        assert!(matches!(result, Ok(INVALID_STATE) | Err(INVALID_STATE)));
        assert!(!transport.is_ready());
        assert_eq!(model.registers[&MSGQ_TAIL], tail);
        assert!(!model.trace.iter().any(|entry| entry.starts_with("w:")));
    }
}

fn gp104_archive() -> Vec<u8> {
    let mut bytes = vec![0u8; 811008];
    fn put(bytes: &mut [u8], at: usize, words: &[u32]) {
        for (index, word) in words.iter().enumerate() {
            bytes[at + 4 * index..at + 4 * (index + 1)].copy_from_slice(&word.to_le_bytes());
        }
    }
    for (index, (id, lsb, lazy, words)) in [
        (
            3,
            0x39300,
            1,
            [0x3a000, 0x3500, 0x900, 0x100, 0x3400, 0x3de00, 0x100],
        ),
        (
            2,
            0x3df00,
            1,
            [0x3e000, 0x5c00, 0xb00, 0x100, 0x5e00, 0x44700, 0x100],
        ),
        (
            0,
            0x44800,
            0,
            [0x45000, 0x31300, 0x18200, 0x100, 0x5e00, 0x8e500, 0x100],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        put(&mut bytes, (index + 1) * 24, &[id, lsb, 7, lazy, 2]);
        put(&mut bytes, lsb as usize + 64, &[1, 1, id, 1, 2, 0]);
        put(&mut bytes, lsb as usize + 192, &words);
    }
    bytes
}

#[test]
fn gp104_stock_bootstrap_frames_follow_fresh_init_and_registration_ack() {
    let mut model = gp104_model();
    let mut bootstrap = Bootstrap::new();
    let input = Firmware::from_archive(&gp104_archive()).unwrap();
    assert_eq!(bootstrap.run(&mut model, input), Ok(()));
    assert_eq!(
        model.gp104_commands,
        [
            (
                LPQ_OFFSET,
                unhex("000a00001b00000000000000000000000100000000000000")
            ),
            (
                LPQ_OFFSET + COMMAND_ELEMENT,
                unhex("000a02001b00000000000000000000000200000001000000")
            ),
            (
                LPQ_OFFSET + 2 * COMMAND_ELEMENT,
                unhex("000a02001b00000000000000000000000300000001000000")
            ),
        ]
    );
    // 0x1b is added by _nv052461rm; the constructor submitted byte 4 as zero.
    assert!(!model
        .trace
        .iter()
        .any(|entry| entry.contains("10a800") || entry.contains("10a804")));
    assert_eq!(model.binding_checks, 5);
    assert_eq!(
        bootstrap.run(&mut model, input).unwrap_err().stage,
        Stage::Ownership
    );
    assert_eq!(model.gp104_commands.len(), 3);
}

#[test]
fn gp104_bootstrap_rejects_bad_inputs_before_command() {
    let mut bytes = gp104_archive();
    let input = Firmware::from_archive(&bytes).unwrap();
    bytes[0x44800 + 80] = 1;
    assert!(Firmware::from_archive(&bytes).is_none());
    assert!(Firmware::from_archive(&gp104_archive()[..0x8e500]).is_none());

    let mut model = gp104_model();
    model.stale_binding_at = Some(1);
    let error = Bootstrap::new().run(&mut model, input).unwrap_err();
    assert_eq!(error.stage, Stage::Ownership);
    assert!(!error.may_have_written && model.trace.is_empty());

    let mut model = gp104_model();
    model.registers.insert(gp104_pmu::PMU_CPUCTL, 0xbadf_1301);
    let error = Bootstrap::new().run(&mut model, input).unwrap_err();
    assert_eq!(error.stage, Stage::PmuControl);
    assert!(!error.may_have_written);
    assert!(model.gp104_commands.is_empty());

    let mut model = gp104_model();
    model.registers.insert(MSGQ_HEAD, 0);
    assert_eq!(
        Bootstrap::new().run(&mut model, input).unwrap_err().stage,
        Stage::Init
    );
    assert!(!model.trace.iter().any(|entry| entry.starts_with("w:")));
    assert!(model.gp104_commands.is_empty());

    let mut model = gp104_model();
    model.surface[(MSGQ_OFFSET + 0x22) as usize] = 4;
    model.surface[(MSGQ_OFFSET + 0x23) as usize] = 0;
    assert_eq!(
        Bootstrap::new().run(&mut model, input).unwrap_err().stage,
        Stage::Init
    );
    assert!(!model.trace.iter().any(|entry| entry.starts_with("w:")));
}

#[test]
fn gp104_bootstrap_never_crosses_failed_stage_or_polls_unbounded() {
    let input = Firmware::from_archive(&gp104_archive()).unwrap();
    let mut model = gp104_model();
    model.replies[0].4 = 1;
    let mut bootstrap = Bootstrap::new();
    let error = bootstrap.run(&mut model, input).unwrap_err();
    assert_eq!(error.stage, Stage::RegisterWpr);
    assert!(error.may_have_written);
    assert_eq!(model.gp104_commands.len(), 1);
    assert_eq!(
        bootstrap.run(&mut model, input).unwrap_err().stage,
        Stage::Ownership
    );
    assert_eq!(model.gp104_commands.len(), 1);

    let mut model = gp104_model();
    model.skip_gp104_writeback = true;
    let error = Bootstrap::new().run(&mut model, input).unwrap_err();
    assert_eq!(
        (error.stage, error.status),
        (Stage::RegisterWpr, INVALID_STATE)
    );
    assert_eq!(model.gp104_commands.len(), 1);

    let mut model = gp104_model();
    model.replies[1].5 = 1;
    assert_eq!(
        Bootstrap::new().run(&mut model, input).unwrap_err().stage,
        Stage::Fecs
    );
    assert_eq!(model.gp104_commands.len(), 2);

    let mut model = gp104_model();
    model.stale_binding_at = Some(3);
    assert_eq!(
        Bootstrap::new().run(&mut model, input).unwrap_err().stage,
        Stage::Fecs
    );
    assert_eq!(model.gp104_commands.len(), 1);

    let mut model = gp104_model();
    model.registers.insert(GP104_COMMAND_TAIL + 4, 1);
    assert_eq!(
        Bootstrap::new().run(&mut model, input).unwrap_err().stage,
        Stage::RegisterWpr
    );
    assert!(model.gp104_commands.is_empty());

    let mut model = gp104_model();
    model.replies.clear();
    model.checks = vec![0; 1024];
    model.checks.push(TIMEOUT.0);
    let error = Bootstrap::new().run(&mut model, input).unwrap_err();
    assert_eq!((error.stage, error.status), (Stage::RegisterWpr, TIMEOUT));
    assert_eq!(model.passes, 1026);
    assert_eq!(model.gp104_commands.len(), 1);
}

#[test]
fn gp104_accepts_reply_after_1024_polls_before_deadline() {
    let input = Firmware::from_archive(&gp104_archive()).unwrap();
    let mut model = gp104_model();
    for (index, reply) in model.replies.iter_mut().enumerate() {
        reply.0 = 1025 + index as u32;
    }
    model.checks = vec![0; 1030];
    assert_eq!(Bootstrap::new().run(&mut model, input), Ok(()));
    assert!(model.passes >= 1027);
}

#[test]
#[ignore = "requires exact archived signed GP104 WPR input path"]
fn gp104_signed_archive_offline() {
    let path = std::env::var("NV_RS_GP104_WPR_ARCHIVE").unwrap();
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(
        sha256(&bytes),
        "adebb10f68e695a6bfe28a9ac220a2fde2ba030fa811fd28edf3a28a9763778f"
    );
    let input = Firmware::from_archive(&bytes).unwrap();
    assert_eq!(Bootstrap::new().run(&mut gp104_model(), input), Ok(()));
}
