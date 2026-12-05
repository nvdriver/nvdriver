#include <assert.h>
#include <stdint.h>
#include "gp100_cold_bounds.h"

int main(void)
{
    assert(!GP100_BAR0_COVERS(GP100_BAR0_MAPPED_BYTES - 1, 0));
    assert(!GP100_BAR0_COVERS(0x00340000, GP100_LAST_FBPA_AMOUNT));
    assert(GP100_BAR0_COVERS(GP100_BAR0_MAPPED_BYTES, GP100_LAST_FBPA_AMOUNT));
    assert(!GP100_BAR0_COVERS(GP100_BAR0_MAPPED_BYTES,
                              GP100_LAST_FBPA_AMOUNT + 4));
    return 0;
}
