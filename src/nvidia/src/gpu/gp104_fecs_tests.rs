extern crate std;

use super::*;
use std::vec::Vec;

struct Model {
    running: bool,
    initial_mailbox: u32,
    clear_works: bool,
    frontend_busy: bool,
    current_context: u32,
    reply: u32,
    post_hold: Result<(), i32>,
    hold_checks: usize,
    mailbox: u32,
    writes: Vec<(u32, u32)>,
}

impl Model {
    fn new() -> Self {
        Self {
            running: true,
            initial_mailbox: READY,
            clear_works: true,
            frontend_busy: false,
            current_context: 0,
            reply: 0xb8b00, // GTX 1070 example in #358, not a P104 default
            post_hold: Ok(()),
            hold_checks: 0,
            mailbox: READY,
            writes: Vec::new(),
        }
    }
}

impl RegisterIo for Model {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(match offset {
            FECS_CPUCTL | GPCCS_CPUCTL if !self.running => 0x10,
            FECS_CPUCTL | GPCCS_CPUCTL => FALCON_RUNNING,
            FECS_BOOTVEC => P104_BOOTVEC,
            FECS_MAILBOX0 if self.writes.is_empty() => self.initial_mailbox,
            FECS_MAILBOX0 => self.mailbox,
            FECS_CURRENT_CONTEXT => self.current_context,
            FECS_HOST_PENDING | GR_STATUS => u32::from(self.frontend_busy),
            _ => panic!("unexpected register {offset:#x}"),
        })
    }

    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.writes.push((offset, value));
        if offset == FECS_MAILBOX0 && self.clear_works {
            self.mailbox = value;
        }
        if offset == FECS_METHOD_PUSH {
            self.mailbox = self.reply;
        }
        Ok(())
    }
}

impl HeldIo for Model {
    fn verify_hold(&mut self) -> Result<(), i32> {
        self.hold_checks += 1;
        if self.hold_checks == 1 {
            Ok(())
        } else {
            self.post_hold
        }
    }
}

#[test]
fn gp104_fecs_probes_fresh_reply_only_on_the_running_pair() {
    let mut io = Model::new();
    let receipt = discover(&mut io, || panic!("ready reply did not need to wait")).unwrap();
    assert_eq!(receipt.main_context_bytes, 0xb8b00);
    assert_eq!(io.hold_checks, 2);
    assert_eq!(io.writes, [(0x409800, 0), (0x409500, 0), (0x409504, 0x10)]);
}

#[test]
fn gp104_fecs_does_not_send_to_a_halted_unavailable_or_busy_engine() {
    let mut io = Model::new();
    io.running = false;
    assert!(matches!(discover(&mut io, || {}), Err(Failure::State(_))));
    assert!(io.writes.is_empty());
    io.running = true;
    io.initial_mailbox = 0xbadf1301;
    assert_eq!(
        discover(&mut io, || {}),
        Err(Failure::Unavailable(FECS_MAILBOX0, 0xbadf1301))
    );
    assert!(io.writes.is_empty());
    io.initial_mailbox = READY;
    io.frontend_busy = true;
    assert_eq!(
        discover(&mut io, || {}),
        Err(Failure::Frontend(FECS_HOST_PENDING, 1))
    );
    assert!(io.writes.is_empty());
}

#[test]
fn gp104_fecs_rejects_stale_clear_and_never_uses_a_fallback_size() {
    let mut io = Model::new();
    io.clear_works = false;
    assert_eq!(discover(&mut io, || {}), Err(Failure::Reply(READY)));
    assert_eq!(io.writes, [(FECS_MAILBOX0, 0)]);
    assert_eq!(io.hold_checks, 2);

    let mut io = Model::new();
    io.reply = 0;
    let mut delays = 0;
    assert_eq!(discover(&mut io, || delays += 1), Err(Failure::Timeout));
    assert_eq!(delays, POLLS);
    assert_eq!(io.writes.len(), 3);
    assert_eq!(io.hold_checks, 2);
}

#[test]
fn gp104_fecs_rejects_reply_if_the_hold_was_lost() {
    let mut io = Model::new();
    io.post_hold = Err(-19);
    assert_eq!(discover(&mut io, || {}), Err(Failure::HoldAfter(-19)));
    assert_eq!(io.hold_checks, 2);
    assert_eq!(io.writes.len(), 3);
}

#[test]
#[ignore = "requires captured stock GP104 WPR and local Nouveau GP104 SEC2 firmware"]
fn gp104_fecs_stock_sec2_is_not_the_pr358_queue_firmware() {
    use crate::gpu::{
        lsf_image::Signature,
        wpr_blob::{FALCON_SEC2, MAX_CLIENTS, WPR_HEADER_BYTES},
    };
    let input = |variable| std::fs::read(std::env::var_os(variable).unwrap()).unwrap();
    let wpr = input("NV_RS_GP104_WPR_BLOB");
    let desc = input("NV_RS_GP104_NOUVEAU_SEC2_DESC");
    let image = input("NV_RS_GP104_NOUVEAU_SEC2_IMAGE");
    let signature = input("NV_RS_GP104_NOUVEAU_SEC2_SIG");
    let word =
        |data: &[u8], at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
    let slot = wpr
        .as_chunks::<WPR_HEADER_BYTES>()
        .0
        .iter()
        .take(MAX_CLIENTS)
        .find(|slot| word(*slot, 0) as u32 == FALCON_SEC2)
        .unwrap();
    let lsb = word(slot, 4);
    let stock = Signature::parse(&wpr[lsb..lsb + 192]).unwrap();
    let nouveau = Signature::parse(&signature).unwrap();
    assert_eq!(
        (stock.falcon_id(), nouveau.falcon_id()),
        (FALCON_SEC2, FALCON_SEC2)
    );
    assert_eq!((stock.version(), nouveau.version()), (2, 1));
    let image_base = word(&wpr, lsb + 192);
    let stock_code = image_base + word(&wpr, lsb + 220);
    let stock_data = image_base + word(&wpr, lsb + 228);
    let nv_code = word(&desc, 96) + word(&desc, 116);
    let nv_data = word(&desc, 96) + word(&desc, 124);
    assert_ne!(
        &wpr[stock_code..stock_code + 64],
        &image[nv_code..nv_code + 64]
    );
    assert_ne!(
        &wpr[stock_data..stock_data + 64],
        &image[nv_data..nv_data + 64]
    );
}

#[test]
fn gp104_fecs_rejects_a_valid_current_context_before_writes() {
    let mut io = Model::new();
    io.current_context = VALID_CONTEXT;
    assert_eq!(
        discover(&mut io, || {}),
        Err(Failure::Frontend(FECS_CURRENT_CONTEXT, VALID_CONTEXT))
    );
    assert!(io.writes.is_empty());
}
