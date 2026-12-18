#ifndef OPENSOUNDCARD_MANAGER_BRIDGING_HEADER_H
#define OPENSOUNDCARD_MANAGER_BRIDGING_HEADER_H

#include <fcntl.h>
#include "opensoundcard_ffi.h"

static inline int osc_manager_set_nosigpipe(int fd) {
#ifdef F_SETNOSIGPIPE
  return fcntl(fd, F_SETNOSIGPIPE, 1);
#else
  (void)fd;
  return 0;
#endif
}

#endif
