#include "ring.h"

/* Ring's ring_vm_error() passerror path returns without clearing
 * lActiveError (vmerror.c:27-30), permanently suppressing all later
 * errors. Bolt clears the flag before each handler dispatch so every
 * request gets a fresh error state. Upstream issue drafted. */
void bolt_vm_clear_error_flag(void *pVM) {
    if (pVM == NULL) {
        return;
    }
    ((VM *)pVM)->lActiveError = 0;
    ((VM *)pVM)->lPassError = 0;
}

/* Reports whether the VM currently has an active error. Used to detect
 * a failed ring_vm_runcode definition (the C API returns void, so the
 * error flag is the only failure signal). */
int bolt_vm_error_active(void *pVM) {
    if (pVM == NULL) {
        return 0;
    }
    return ((VM *)pVM)->lActiveError != 0;
}
