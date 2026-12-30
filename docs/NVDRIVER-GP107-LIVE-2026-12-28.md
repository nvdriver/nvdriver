# NVDRIVER GP107 LIVE — 2026-12-28/29

Host: Omarchy, GTX 1050 Ti 4GB (GP107, 01:00.0), drzewo ~/scratch/nvdriver-gp107,
branch gp107/upstream-d4dcc38f. Zakaz: bez rebootu i bez commita do odwołania
przez Szymona. Desktop (greetd) wyłączony na czas bringupu.

## Procedura live / recovery (skrypty w ~/scratch/)
- Run: `sudo ~/scratch/nvrs-run.sh <clock 0|1> <pack_variant 0|1|2> <tag>`
  (unbind, rmmod, insmod bringup=0 runtime_engines=1, bind, jeden open
  /dev/nvidia-rs-rmapi-gpu0, log /var/log/nvrs-<tag>.log).
- Recovery czyste: `sudo ~/scratch/nvrs-restore.sh` (rmmod nvidia_rs, stock
  nvidia, probe, greetd; zweryfikowane 2026-12-28 23:42, nvidia-smi OK).
- Recovery po retirement failure: `sudo ~/scratch/nvrs-recover.sh`
  (release_retained + stock). 2026-12-29 20:52 release_retained odmówione
  (-2) po p17 — reboot wymagany, tylko Szymon przy konsoli.
- Build: `make modules` (gate check_kernel_module passed=true).
  Testy: `FBUILD_ALLOW_NOLIB_TEST=1 make test CARGO=$HOME/.cargo/bin/cargo`
  (mise shim cargo zapętla się w ssh non-interactive).

## p7–p16 (poprzedni agent): PMU INIT nie przychodzi
Wszystkie przebiegi clock=1 były pack_variant=1 (linux ACR + WPR tylko
PMU/SEC2) albo variant=2 (shadow sec2-only). PMU HALTED, brak INIT.
Dwie obserwacje były artefaktem pomiaru: status WPR czytany z shadow
(host kopia, zawsze COPY=1), IMEM PMU czytane portem hosta przy LS
(zawsze 0). Protected WPR czyta się jako bad0acxx (PRI error).

## p17 2026-12-29 20:45 — M1: PMU INIT PRZYSZŁO
`nvrs-run.sh 1 0 p17` — pierwszy raz clock=1 + variant=0 (stock ACR z packa
+ pełny WPR z NVDEC/DPU). Dowody (/var/log/nvrs-p17.log):
- po ACR: PMU SCTL 0470=00007021, CPUCTL 0471=00000050, BOOTVEC=00005e00
  (HS ustawił), SEC2 SCTL=00003000 CPUCTL=10 (halted, czeka na bootstrap PMU)
- 02b8 CPUCTL po pmu_ls_start=00000040 (nie halted), 02b6=00010001
  (INIT wait OK + transport ready), 00d1 falcon value 1c24
- register_acr_region + bootstrap_sec2 OK (0185–0188), load_tables OK,
  VFE enable OK (0199=0), read_clock_curve OK (019a=0, count 5c,
  pierwszy punkt 0x116 MHz / 0x6ddd0 uV)
- BLOKER: start_runtime_clock -95 (0223/0204=ffffffa1): NOT_SUPPORTED z
  boost_operating_point(rom,fll,status) w note_operating_point; brak not
  01a1–01a5. Test boost w repo jest #[ignore] z fixture spoza repo.
- Po restore cyklu PMU legacy cycle padł: start_graphics -110 (0224),
  open ETIMEDOUT, brak noty 0002. Unbind po p17: retirement failure,
  "retaining DMA backing until reboot", release_retained odmówione (-2).
  GPU odpięte, moduł retained refcnt=2, desktop off. REBOOT WYMAGANY.

## Zmiany koordynatora (niezacommitowane, na bazie diffu poprzednika)
- gp107_firmware.rs load_acr: dump p17 (0470 PMU, 0480 SEC2, 0490 protected
  WPR, 04c0 IMEM) zaraz po ACR.
- gp107_pmu.rs note_operating_point: noty 04d0–04da (boost freq/pstate,
  GPC nominal/min/max, memory nominal, video max, status count/last, błąd).
- gp107_pmu.rs start_runtime_clock -> Option: błąd konfiguracji clocka przy
  zdrowym transporcie i zweryfikowanym baseline degraduje do pracy bez
  runtime clock (nota 04db=1) zamiast ubijać cykl PMU i legacy fallback.
  Transport failed / cleanup failed nadal = Init error.
- Build make modules OK (gate passed) po każdej zmianie.

## Następny krok po reboocie (Szymon przy konsoli)
1. Po boocie stock nvidia + desktop powinny wrócić same (moduł nvidia_rs
   nie jest zainstalowany w systemie, tylko insmod z drzewa).
2. Przełączenie na nvidia_rs: `sudo ~/scratch/nvrs-live.sh`, potem
   `sudo ~/scratch/nvrs-run.sh 1 0 p19`.
3. Oczekiwane: INIT jak p17, 04d0–04da wyjaśnia boost rejection, 04db=1
   degradacja clocka, start_graphics przez PMU, open OK, brak 0002=3.
4. Potem M3: nvidia-smi/NVML/cuInit; M4 pascal-server smoke; M5 greetd.

## p19 2026-12-29 22:10 — degradacja działa, M2 NIE: start_graphics -110
Branch gp107/stack-2026-12-29 HEAD f326d5dd (WIP p17/p19 + fix serve
degradacji b8770eb7 nota 04e9 + merge #3855 copy engines + #3942 sec2),
gate passed=true, lpwr_gating=false. Baseline stock czysty (smi
580.196.11, 28C, cuInit 0, CC 6.1, greetd active). Sekwencja:
nvrs-live.sh (unbind stock rc=0, bind rs engines=0) -> nvrs-run.sh 1 0 p19
(prepare_remove rc=0, unbind rc=0, rmmod/insmod/probe rc=0, clock=Y
variant=0). Log /var/log/nvrs-p19.log, kopia VM
~/workspace/nvdriver-gp107/nvrs-p19-2026-12-29.log sha256 ace5b7d8.
Dowody (276 not):
- INIT jak p17: 02b8=00000040, 02b6=00010001, bootstrap 0185-0188 OK,
  VFE 0199=0, clock curve 019a=0.
- Boost -95: wejścia 04dc=0003e800 04dd=00000830 04de=00050110
  04df=00040101 04e0=4; 04d0-04d6=ffffffff (sentinele: parse
  pstate/boost padł — CODEMAP §6 hipoteza 3 twarda, wariant formatu
  tabeli ROM płyty Gigabyte 3733), 04d7=5c (92 punkty statusu),
  04d8=52d (1325 MHz ostatni punkt), 04d9=d2924 (862372 uV),
  04da=56 (NvStatus NOT_SUPPORTED), 01b5=ffffffa1 (-95).
- Degradacja wzięta: readback FLL 04e1-04e4=00010001, 04e5-04e8=10200305,
  04db=1. Brak 01a1-01a5 (boost odrzucony, zero zapisów FLL/VID).
- BLOKER NOWY: mimo degradacji start_graphics -110 (0224/0204=ffffff92)
  po notach grafiki 0061-0097, open ETIMEDOUT (errno 110), brak 0002,
  brak 04e9 (serve nie doszedł). M2 FAIL, M3/M4 nieosiągalne.
- Brak retirement/Xid. Restore: prepare_remove EIO (rc=1, 2 próby,
  guard STOP exit 4) — unbind nieforsowany; GPU bound nvidia_rs
  refcnt=2, greetd stopped, desktop off. M5a w tym boocie
  nieosiągalne; stock wróci po reboocie Szymona (moduł tylko insmod).
- Budżet live 1/2; p20 niedozwolone (p19 nieczyste, -110/ETIMEDOUT =
  stop RULES §2.18). Następna hipoteza offline: dlaczego grafika
  timeoutuje po degradacji (PMU cycle/clock=None konsumenci) oraz
  parser pstate/boost vs PR #3845; prepare_remove EIO po -110 do
  audytu (runtime stop po failed open).

## VFIO run27-44 2026-12-30 — M4: cuCtxCreate 0 + CUDA kernel PASS
Seria VFIO (gość, jeden reboot na końcu, Umbriel/greetd/stock przywrócone):
run41 ctx 0 + memcpy HtoD/DtoH verify PASS; run44 PTX addone sm_61
launch/sync/kernel-verify PASS, cuda-rc=0. Łańcuch: MAIN retain dla
runlist 0 + fail-closed bind GR; self-promote w gr_object_alloc (per-TSG
MAIN clone, mapowanie MAIN+globals do PDB kanału, WFI 0x480004) usunął
Xid31; fallbacki preempt/runlist-wait przy braku rezydentnego kontekstu
GR (FECS invalid + GR idle) domknęły ctx. Pascal smoke w gościu
niewykonany (brak binarki w initramfs); otwarte: dwa konteksty CUDA pod
obciążeniem (pending bity HW po fallbackach), M5 greetd na nvidia_rs.
