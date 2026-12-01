#include "ring.h"

/* Ring's ring_vm_error() passerror path returns without clearing
 * lActiveError (vmerror.c:27-30), permanently suppressing all later
 * errors. Bolt clears the flag before each handler dispatch so every
 * request gets a fresh error state. Upstream issue drafted. */
void bolt_vm_clear_error_flag(void *pVM) {
    ((VM *)pVM)->lActiveError = 0;
    ((VM *)pVM)->lPassError = 0;
}
