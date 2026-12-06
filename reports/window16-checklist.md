# Window16/17 checklist (late-SET split)

Module: `c9c4b584e1bca7adf60746ef90565b82db841f17707c5dc6e85da34800b08619`
(rebuild with `make modules` if the tree changed). Tree must be clean.

## Before

1. `sm70-guard.sh` PASS; both V100s P0; route healthy.
2. `git -C /home/master/nvdriver-voyager status --porcelain` empty.
3. Backup exists: `/v/backups/voyager-stack-20261203-2109` (SHA256SUMS OK).
4. Stop lmchat/llama only through `window16.sh`; it does the unbind.

## Window16 — late SET, sanity off

```
cd /home/master/.cache/driver-qa
sudo ./window16.sh 1 9 0
```

Params: `v100_p0_volt_uv=768750 volt_groups=1 volt_init=1
volt_set_late=1 volt_sanity=0 v100_pmu_power=1 v100_pmu_groups=9
v100_pmu_copyout=0 runtime_engines=1`.

Expected:
- groups 1-9: `status 0`, CPUCTL `0x60` (no `0xa7e`);
- VOLT DEVICE/RAIL/POLICY + LOAD: 0; GET: `718750`;
- after SEC2/FECS: three SETs (737500, 756250, 768750), `set=0`;
- `vid0_pwm1` moves from `0x43` toward `0x4c`; no AER.

Stop on the first non-zero/AER. Keep `kmsg-window16.log`.

## Window17 — add the func-5 sanity

Only if window16 is clean:

```
sudo ./window16.sh 1 9 1
```

Adds `volt_sanity=1`; the func-5 RPC carries 737500 (the first ramp
step). Expected: `CMDSTEP unit=0xe func=0x5 step=0x50 status=0`, then
the three SETs.

## After

- Check `bringup note 414300ff`. If `dead0007`: no stock rebind, no warm
  reboot; PSU off/on.
- Record `kmsg-window16/17.log` and the PWM before/after.
- No retry on AER.
