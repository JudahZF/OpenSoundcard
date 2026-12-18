#ifndef OPENSOUNDCARD_MANAGER_BRIDGING_HEADER_H
#define OPENSOUNDCARD_MANAGER_BRIDGING_HEADER_H

#include <fcntl.h>
#include "opensoundcard_ffi.h"

static inline int osc_manager_set_nosigpipe(int fd) {
#ifdef F_NOSIGPIPE
  return fcntl(fd, F_NOSIGPIPE, 1);
#else
  (void)fd;
  return 0;
#endif
}

#endif
