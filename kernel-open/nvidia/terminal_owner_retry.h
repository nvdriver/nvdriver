/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_TERMINAL_OWNER_RETRY_H
#define NV_RS_TERMINAL_OWNER_RETRY_H

#define NV_RS_TERMINAL_RETIRE_MAX_FAILURES 3U

/* True means one more delayed reconciliation is allowed. False is the
 * fail-closed quarantine boundary: references stay retained, but unload must
 * stop waiting for an invariant violation that cannot repair itself. */
static inline bool nv_rs_terminal_retire_retry(unsigned int *failures)
{
    if (!failures)
        return false;
    (*failures)++;
    return *failures < NV_RS_TERMINAL_RETIRE_MAX_FAILURES;
}

#endif
