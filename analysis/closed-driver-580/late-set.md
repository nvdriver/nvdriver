# Late SET: split the VOLT groups from VOLT_SET_VOLTAGE

## Why

Stock 580.178.04 posts the VOLT groups at INIT commands 17-19, then
sends the first `VOLT_SET_VOLTAGE` at command **#259** (VFIO trace,
issue #136 comment `7390853459`). Window15 posted the groups and sent
SET at command ~21, immediately after `VOLT_RAIL_GET_VOLTAGE`; the PMU
took the GPU off the PCIe bus (AER).

The groups must stay in INIT (posting them after FECS halts at
`0x560`/EXCI `0x11`). The SET is the part that belongs late.

## Params (both default 0)

| param | effect |
|---|---|
| `volt_set_late=1` | `init_done` posts groups + LOAD + GET but skips SET; the post-SEC2/FECS path runs SET-only |
| `volt_sanity=1` | send the func 5 sanity RPC (#257 shape) immediately before the late SET |

Requires `volt_groups=1` and `volt_init=1` for the INIT placement.

## Control flow

```
init_done
  runtime_pmu_volt_init_and_scale(..., apply_set = !volt_set_late)
    groups 0x13/0x12/0x14, LOAD, GET
    returns (raised, live_uv, init_ok)

post-SEC2/FECS
  if volt_set_late:
    runtime_pmu_volt_set_only(target_uv, live_uv)
      [volt_sanity: func 5]
      stepped func 2 SETs (<= 25 mV, <= 16 steps)
  else:
    old runtime_pmu_volt_init_and_scale (groups + SET together)
```

`volt_attempted` stays clear after a successful late-mode INIT pass so
the R1 path runs SET-only; it is set when INIT failed, which keeps the
SET closed on a PMU that did not get the groups.

The ramp step is **18,750 uV** (three 6,250 uV VBIOS steps), not the old
25 mV cap. The VFIO trace's first SET (#259) is 737,500 uV from a
718,750 uV boot, and three SETs reach 768,750 uV — exactly the stock
#259-#261 sequence. `MAX_VOLT_STEP_UV` now encodes that step.

## Window16/17

Window16 (late SET, sanity off): `window16.sh` in
`/home/master/.cache/driver-qa/`.

```
sudo insmod kernel-open/nvidia_rs.ko pci_target=0000:03:00.0 \
  v100_p0_volt_uv=768750 volt_groups=1 volt_init=1 volt_set_late=1 \
  v100_pmu_power=1 v100_pmu_groups=9 v100_pmu_copyout=0 runtime_engines=1
```

Success: groups 1-9 status 0, VOLT 3 + LOAD + GET status 0, the late
SET returns 0 and PWM/µV moves, no AER. This is the one variable
against window15 (SET at ~#21). Stop at the first non-zero/AER.

Window17 (only if 16 is clean): add `volt_sanity=1`; the func-5 sanity
runs before the SET. Success: sanity status 0, SET status 0, no AER.
Stop on the first AER; `dead0007` -> PSU cold boot, no rebind.

## Open

- Stock's #257/#258 non-zero fields and the #39-258 command gap.
- The `+0x460` callback invoker: `_nv050320rm` installs
  `_nv014814rm` there, but `_nv050291rm` enables bits 8/9 and calls
  `obj+0x350`, a different callback. Their relationship is open.
- The 0xC0 struct's remaining 0xB8 bytes (assumed zero from the trace).
