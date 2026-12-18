#include "OpenSoundcardDevice.h"

#include "opensoundcard_ffi.h"
#include "OpenSoundcardFFILayout.h"

#include <CoreAudio/AudioHardwareBase.h>
#include <CoreAudioTypes/CoreAudioBaseTypes.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <mach/mach_time.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

_Static_assert(Tunnel == OPENSOUNDCARD_PROTOCOL_TUNNEL,
               "OscProtocolProfile Tunnel must match the driver profile ID");

/* The macOS 15 SDK lacks the names for these CoreAudio selectors. */
enum {
  OpenSoundcardWantsControlsRestored = 'resc',
  OpenSoundcardWantsStreamFormatsRestored = 'resf',
};

#define OPENSOUNDCARD_BRIDGE_READ_FRAMES ((UInt32)256)
#define OPENSOUNDCARD_BRIDGE_READ_SAMPLES                                      \
  ((size_t)OPENSOUNDCARD_MAX_CHANNEL_COUNT *                                   \
   (size_t)OPENSOUNDCARD_BRIDGE_READ_FRAMES)
#define OPENSOUNDCARD_BRIDGE_READ_BYTES                                        \
  (OPENSOUNDCARD_BRIDGE_READ_SAMPLES * sizeof(Float32))
#define OPENSOUNDCARD_BRIDGE_DRAIN_READ_LIMIT 8
#define OPENSOUNDCARD_INPUT_RESET_PENDING UINT_FAST64_MAX
#define OPENSOUNDCARD_RING_PERIOD_COUNT ((UInt32)4)
#define OPENSOUNDCARD_STATUS_INTERVAL_SECONDS 0.1
#define OPENSOUNDCARD_CONFIG_TEXT_BYTES 512

typedef struct OpenSoundcardDeviceState {
  void *engine;
  void *output_engine;
  int bridge_dir_fd;
  uid_t bridge_owner_uid;
  bool bridge_owner_known;
  char persisted_config[OPENSOUNDCARD_CONFIG_TEXT_BYTES];
  int pcm_bridge_fd;
  int output_pcm_bridge_fd;
  size_t pcm_bridge_pending_bytes;
  bool discard_partial_frame;
  Float32 pcm_bridge_samples[OPENSOUNDCARD_BRIDGE_READ_SAMPLES];
  size_t output_offset;
  size_t output_pending_bytes;
  Float32 output_samples[OPENSOUNDCARD_BRIDGE_READ_SAMPLES];
  UInt32 protocol_profile;
  Float64 sample_rate;
  UInt32 channel_count;
  UInt32 buffer_frames;
  atomic_uint running_client_count;
  atomic_uint_fast64_t input_discard_before;
  atomic_bool demo_tone_enabled;
  atomic_bool bridge_stop;
  pthread_t bridge_thread;
  bool bridge_thread_started;
  UInt64 host_time_anchor;
  Float64 host_ticks_per_frame;
  UInt64 clock_seed;
  Float64 demo_tone_phase;
  bool initialized;
} OpenSoundcardDeviceState;

static OpenSoundcardDeviceState g_device = {
    .engine = NULL,
    .output_engine = NULL,
    .bridge_dir_fd = -1,
    .bridge_owner_uid = 0,
    .bridge_owner_known = false,
    .persisted_config = {0},
    .pcm_bridge_fd = -1,
    .output_pcm_bridge_fd = -1,
    .pcm_bridge_pending_bytes = 0,
    .pcm_bridge_samples = {0},
    .protocol_profile = OPENSOUNDCARD_PROTOCOL_GIGAACE,
    .sample_rate = OPENSOUNDCARD_GIGAACE_SAMPLE_RATE,
    .channel_count = OPENSOUNDCARD_DEFAULT_CHANNEL_COUNT,
    .buffer_frames = OPENSOUNDCARD_DEFAULT_BUFFER_FRAMES,
    .running_client_count = 0,
    .demo_tone_enabled = false,
    .bridge_stop = false,
    .bridge_thread_started = false,
    .host_time_anchor = 0,
    .host_ticks_per_frame = 0.0,
    .clock_seed = 1,
    .demo_tone_phase = 0.0,
    .initialized = false,
};

static bool OpenSoundcardProtocolHasOutput(UInt32 protocol_profile) {
  return protocol_profile == OPENSOUNDCARD_PROTOCOL_ACE_CLASSIC ||
         protocol_profile == OPENSOUNDCARD_PROTOCOL_AES67 ||
         protocol_profile == OPENSOUNDCARD_PROTOCOL_TUNNEL;
}

static bool OpenSoundcardObjectExists(AudioObjectID object_id) {
  return object_id == kAudioObjectPlugInObject ||
         object_id == OPENSOUNDCARD_DEVICE_OBJECT_ID ||
         object_id == OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID ||
         (object_id == OPENSOUNDCARD_OUTPUT_STREAM_OBJECT_ID &&
          OpenSoundcardProtocolHasOutput(g_device.protocol_profile));
}

static bool OpenSoundcardIsGlobalScope(AudioObjectPropertyScope scope) {
  return scope == kAudioObjectPropertyScopeGlobal ||
         scope == kAudioObjectPropertyScopeWildcard;
}

static bool OpenSoundcardIsInputScope(AudioObjectPropertyScope scope) {
  return scope == kAudioObjectPropertyScopeInput ||
         scope == kAudioObjectPropertyScopeWildcard;
}

static bool
OpenSoundcardScopeExposesInputStream(AudioObjectPropertyScope scope) {
  return scope == kAudioObjectPropertyScopeGlobal ||
         scope == kAudioObjectPropertyScopeInput ||
         scope == kAudioObjectPropertyScopeWildcard;
}

static bool
OpenSoundcardScopeExposesOutputStream(AudioObjectPropertyScope scope) {
  return OpenSoundcardProtocolHasOutput(g_device.protocol_profile) &&
         (scope == kAudioObjectPropertyScopeGlobal ||
          scope == kAudioObjectPropertyScopeOutput ||
          scope == kAudioObjectPropertyScopeWildcard);
}

static bool OpenSoundcardIsMainElement(AudioObjectPropertyElement element) {
  return element == kAudioObjectPropertyElementMain ||
         element == kAudioObjectPropertyElementWildcard;
}

typedef struct OpenSoundcardRuntimeConfig {
  bool demo_tone_enabled;
  UInt32 protocol_profile;
  UInt32 sample_rate;
  UInt32 channel_count;
  UInt32 buffer_frames;
} OpenSoundcardRuntimeConfig;

static bool OpenSoundcardProtocolProfileAllowed(UInt32 value) {
  return value == OPENSOUNDCARD_PROTOCOL_GIGAACE ||
         value == OPENSOUNDCARD_PROTOCOL_ACE_CLASSIC ||
         value == OPENSOUNDCARD_PROTOCOL_AES67 ||
         value == OPENSOUNDCARD_PROTOCOL_TUNNEL;
}

static Float64
OpenSoundcardSampleRateForConfig(const OpenSoundcardRuntimeConfig *config) {
  switch (config->protocol_profile) {
  case OPENSOUNDCARD_PROTOCOL_ACE_CLASSIC:
    return OPENSOUNDCARD_ACE_SAMPLE_RATE;
  case OPENSOUNDCARD_PROTOCOL_AES67:
    return config->sample_rate == OPENSOUNDCARD_AES67_HIGH_SAMPLE_RATE
               ? OPENSOUNDCARD_AES67_HIGH_SAMPLE_RATE
               : OPENSOUNDCARD_AES67_DEFAULT_SAMPLE_RATE;
  case OPENSOUNDCARD_PROTOCOL_TUNNEL:
    return OPENSOUNDCARD_TUNNEL_SAMPLE_RATE;
  default:
    return OPENSOUNDCARD_GIGAACE_SAMPLE_RATE;
  }
}

static OscProtocolProfile OpenSoundcardFFIProfile(UInt32 protocol_profile) {
  switch (protocol_profile) {
  case OPENSOUNDCARD_PROTOCOL_ACE_CLASSIC:
    return AceClassic;
  case OPENSOUNDCARD_PROTOCOL_AES67:
    return Aes67;
  case OPENSOUNDCARD_PROTOCOL_TUNNEL:
    return Tunnel;
  default:
    return GigaAce;
  }
}

static Float64 OpenSoundcardActiveSampleRate(void) {
  return g_device.sample_rate;
}

static UInt32 OpenSoundcardActiveChannelCount(void) {
  if (g_device.protocol_profile == OPENSOUNDCARD_PROTOCOL_ACE_CLASSIC) {
    return OPENSOUNDCARD_DEFAULT_CHANNEL_COUNT;
  }

  return g_device.channel_count > 0 ? g_device.channel_count
                                    : OPENSOUNDCARD_DEFAULT_CHANNEL_COUNT;
}

static UInt32 OpenSoundcardActiveOutputChannelCount(void) {
  if (g_device.protocol_profile == OPENSOUNDCARD_PROTOCOL_ACE_CLASSIC) {
    return OPENSOUNDCARD_DEFAULT_CHANNEL_COUNT;
  }
  if (OpenSoundcardProtocolHasOutput(g_device.protocol_profile)) {
    return OpenSoundcardActiveChannelCount();
  }
  return 0;
}

static UInt32 OpenSoundcardActiveBufferFrames(void) {
  return g_device.buffer_frames > 0 ? g_device.buffer_frames
                                    : OPENSOUNDCARD_DEFAULT_BUFFER_FRAMES;
}

static bool OpenSoundcardChannelCountAllowed(UInt32 value) {
  return value == 2 || value == 8 || value == 16 || value == 32 ||
         value == 64 || value == OPENSOUNDCARD_MAX_CHANNEL_COUNT;
}

static bool OpenSoundcardBufferFramesAllowed(UInt32 value) {
  return value == 64 || value == 128 || value == 256 || value == 512 ||
         value == 1024 || value == 2048;
}

static bool OpenSoundcardParseUInt32(const char *value, UInt32 *out_value) {
  value += strspn(value, " \t");
  if (*value < '0' || *value > '9') {
    return false;
  }

  char *end = NULL;
  const unsigned long parsed = strtoul(value, &end, 10);
  if (end == value || parsed > UINT32_MAX ||
      end[strspn(end, " \t\r")] != '\0') {
    return false;
  }
  *out_value = (UInt32)parsed;
  return true;
}

static void OpenSoundcardClosePcmBridge(void);
static void OpenSoundcardCloseOutputPcmBridge(void);

/* install-plugin.sh writes the intended manager UID into the bundle's
 * Info.plist. Without it the bridge stays disabled. */
static bool OpenSoundcardLoadBridgeOwner(uid_t *out_uid) {
  CFBundleRef bundle =
      CFBundleGetBundleWithIdentifier(CFSTR(OPENSOUNDCARD_BUNDLE_ID));
  if (bundle == NULL) {
    return false;
  }
  CFTypeRef value = CFBundleGetValueForInfoDictionaryKey(
      bundle, CFSTR(OPENSOUNDCARD_BRIDGE_OWNER_UID_KEY));
  SInt64 uid = 0;
  if (value == NULL || CFGetTypeID(value) != CFNumberGetTypeID() ||
      !CFNumberGetValue((CFNumberRef)value, kCFNumberSInt64Type, &uid) ||
      uid <= 0 || uid > (SInt64)UINT32_MAX || (uid_t)uid == getuid()) {
    return false;
  }
  *out_uid = (uid_t)uid;
  return true;
}

static bool OpenSoundcardBridgeDirectoryTrusted(int fd) {
  struct stat status;
  return fstat(fd, &status) == 0 && S_ISDIR(status.st_mode) &&
         status.st_uid == g_device.bridge_owner_uid &&
         (status.st_mode & 0077) == 0;
}

static bool OpenSoundcardBridgeFileOwnerAllowed(uid_t uid) {
  return uid == getuid() || uid == g_device.bridge_owner_uid;
}

static void OpenSoundcardCloseBridgeDirectory(void) {
  OpenSoundcardClosePcmBridge();
  OpenSoundcardCloseOutputPcmBridge();
  if (g_device.bridge_dir_fd >= 0) {
    close(g_device.bridge_dir_fd);
    g_device.bridge_dir_fd = -1;
  }
}

/* Opens or revalidates the shared bridge directory. Only init and the status
 * tick call this, so a missing directory costs one lstat per status tick. The
 * driver never creates the directory: the manager owns it. */
static bool OpenSoundcardRefreshBridgeDirectory(void) {
  if (!g_device.bridge_owner_known) {
    return false;
  }

  struct stat path_status;
  const bool path_exists =
      lstat(OPENSOUNDCARD_BRIDGE_DIRECTORY_PATH, &path_status) == 0;
  if (g_device.bridge_dir_fd >= 0) {
    struct stat fd_status;
    if (path_exists && fstat(g_device.bridge_dir_fd, &fd_status) == 0 &&
        fd_status.st_dev == path_status.st_dev &&
        fd_status.st_ino == path_status.st_ino &&
        OpenSoundcardBridgeDirectoryTrusted(g_device.bridge_dir_fd)) {
      return true;
    }
    OpenSoundcardCloseBridgeDirectory();
  }
  if (!path_exists) {
    return false;
  }

  const int fd = open(OPENSOUNDCARD_BRIDGE_DIRECTORY_PATH,
                      O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
  if (fd < 0) {
    return false;
  }
  if (!OpenSoundcardBridgeDirectoryTrusted(fd)) {
    close(fd);
    return false;
  }
  g_device.bridge_dir_fd = fd;
  return true;
}

/* Writes name via a temporary file and rename. New files inherit the bridge
 * directory ACL, so the manager can read what the driver writes. */
static bool OpenSoundcardWriteFileAtomically(int dir_fd, const char *name,
                                             const void *bytes, size_t size) {
  char temporary_name[NAME_MAX];
  const int length =
      snprintf(temporary_name, sizeof(temporary_name), ".%s.tmp", name);
  if (length <= 0 || (size_t)length >= sizeof(temporary_name)) {
    return false;
  }
  (void)unlinkat(dir_fd, temporary_name, 0);
  const int fd =
      openat(dir_fd, temporary_name,
             O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0600);
  if (fd < 0) {
    return false;
  }
  const uint8_t *cursor = (const uint8_t *)bytes;
  size_t remaining = size;
  while (remaining > 0) {
    const ssize_t written = write(fd, cursor, remaining);
    if (written > 0) {
      cursor += written;
      remaining -= (size_t)written;
    } else if (written < 0 && errno == EINTR) {
      continue;
    } else {
      break;
    }
  }
  close(fd);
  if (remaining == 0 &&
      renameat(dir_fd, temporary_name, dir_fd, name) == 0) {
    return true;
  }
  (void)unlinkat(dir_fd, temporary_name, 0);
  return false;
}

static OpenSoundcardRuntimeConfig OpenSoundcardDefaultRuntimeConfig(void) {
  OpenSoundcardRuntimeConfig config = {
      .demo_tone_enabled = false,
      .protocol_profile = OPENSOUNDCARD_PROTOCOL_GIGAACE,
      .sample_rate = 0, /* Use the profile default for legacy configs. */
      .channel_count = OPENSOUNDCARD_DEFAULT_CHANNEL_COUNT,
      .buffer_frames = OPENSOUNDCARD_DEFAULT_BUFFER_FRAMES,
  };
  return config;
}

static bool
OpenSoundcardApplyRuntimeConfigLine(OpenSoundcardRuntimeConfig *config,
                                    char *line) {
  char *separator = strchr(line, '=');
  if (separator == NULL) {
    return false;
  }

  *separator = '\0';
  const char *key = line;
  const char *value = separator + 1;
  if (strcmp(key, "demo_tone_enabled") == 0) {
    UInt32 enabled;
    config->demo_tone_enabled =
        OpenSoundcardParseUInt32(value, &enabled) && enabled != 0;
  } else if (strcmp(key, "protocol_profile") == 0) {
    return OpenSoundcardParseUInt32(value, &config->protocol_profile);
  } else if (strcmp(key, "sample_rate") == 0) {
    return OpenSoundcardParseUInt32(value, &config->sample_rate) &&
           config->sample_rate != 0;
  } else if (strcmp(key, "channel_count") == 0) {
    return OpenSoundcardParseUInt32(value, &config->channel_count);
  } else if (strcmp(key, "buffer_frames") == 0) {
    return OpenSoundcardParseUInt32(value, &config->buffer_frames);
  }
  return true;
}

/* Reads a small regular config file owned by an allowed UID and parses it. */
static bool OpenSoundcardReadRuntimeConfig(int dir_fd, const char *name,
                                           uid_t allowed_uid,
                                           OpenSoundcardRuntimeConfig *config) {
  if (dir_fd < 0) {
    return false;
  }
  const int fd = openat(dir_fd, name,
                        O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
  if (fd < 0) {
    return false;
  }
  struct stat status;
  if (fstat(fd, &status) != 0 || !S_ISREG(status.st_mode) ||
      (status.st_uid != getuid() && status.st_uid != allowed_uid)) {
    close(fd);
    return false;
  }
  char buffer[OPENSOUNDCARD_CONFIG_TEXT_BYTES];
  const ssize_t result = read(fd, buffer, sizeof(buffer) - 1);
  close(fd);
  if (result <= 0 || result != status.st_size ||
      memchr(buffer, '\0', (size_t)result) != NULL) {
    return false;
  }
  buffer[result] = '\0';

  OpenSoundcardRuntimeConfig parsed = {.protocol_profile = UINT32_MAX};
  char *saveptr = NULL;
  for (char *line = strtok_r(buffer, "\n", &saveptr); line != NULL;
       line = strtok_r(NULL, "\n", &saveptr)) {
    if (!OpenSoundcardApplyRuntimeConfigLine(&parsed, line)) {
      return false;
    }
  }
  /* Legacy configs omit the sample rate and use the profile default. */
  if (!OpenSoundcardProtocolProfileAllowed(parsed.protocol_profile) ||
      !OpenSoundcardChannelCountAllowed(parsed.channel_count) ||
      !OpenSoundcardBufferFramesAllowed(parsed.buffer_frames) ||
      (parsed.sample_rate != 0 &&
       parsed.sample_rate != OpenSoundcardSampleRateForConfig(&parsed))) {
    return false;
  }
  *config = parsed;
  return true;
}

/* The sandboxed driver host may write only to temporary and cache directories.
 * The _coreaudiod cache directory persists across reboots, unlike /tmp. */
static int OpenSoundcardOpenCacheDirectory(void) {
  char path[PATH_MAX];
  const size_t length = confstr(_CS_DARWIN_USER_CACHE_DIR, path, sizeof(path));
  if (length == 0 || length > sizeof(path)) {
    return -1;
  }
  return open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
}

static void
OpenSoundcardPersistRuntimeConfig(const OpenSoundcardRuntimeConfig *config) {
  char text[OPENSOUNDCARD_CONFIG_TEXT_BYTES];
  const int length = snprintf(
      text, sizeof(text),
      "protocol_profile=%u\nsample_rate=%u\n"
      "channel_count=%u\nbuffer_frames=%u\n",
      (unsigned)config->protocol_profile,
      (unsigned)OpenSoundcardSampleRateForConfig(config),
      (unsigned)config->channel_count, (unsigned)config->buffer_frames);
  if (length <= 0 || (size_t)length >= sizeof(text) ||
      strcmp(text, g_device.persisted_config) == 0) {
    return;
  }
  const int dir_fd = OpenSoundcardOpenCacheDirectory();
  if (dir_fd < 0) {
    return;
  }
  if (OpenSoundcardWriteFileAtomically(dir_fd,
                                       OPENSOUNDCARD_PERSISTED_CONFIG_NAME,
                                       text, (size_t)length)) {
    memcpy(g_device.persisted_config, text, (size_t)length + 1);
  }
  close(dir_fd);
}

/* Loads the manager's live config. When it is missing (for example after a
 * reboot cleared /tmp) and use_persisted is set, falls back to the driver's
 * persisted copy. A live config is persisted so the next driver start uses
 * the same settings. */
static OpenSoundcardRuntimeConfig
OpenSoundcardLoadRuntimeConfig(bool use_persisted) {
  OpenSoundcardRuntimeConfig config = OpenSoundcardDefaultRuntimeConfig();
  if (OpenSoundcardReadRuntimeConfig(
          g_device.bridge_dir_fd, OPENSOUNDCARD_BRIDGE_CONTROL_NAME,
          g_device.bridge_owner_uid, &config)) {
    OpenSoundcardPersistRuntimeConfig(&config);
    return config;
  }

  if (!use_persisted) {
    return config;
  }
  const int cache_fd = OpenSoundcardOpenCacheDirectory();
  if (cache_fd >= 0) {
    (void)OpenSoundcardReadRuntimeConfig(cache_fd,
                                         OPENSOUNDCARD_PERSISTED_CONFIG_NAME,
                                         getuid(), &config);
    close(cache_fd);
  }
  config.demo_tone_enabled = false;
  return config;
}

static UInt64 OpenSoundcardHostTicksForSeconds(Float64 seconds) {
  mach_timebase_info_data_t timebase;
  if (mach_timebase_info(&timebase) != KERN_SUCCESS || timebase.numer == 0) {
    return 0;
  }

  const Float64 nanoseconds = seconds * 1000000000.0;
  return (UInt64)((nanoseconds * (Float64)timebase.denom) /
                  (Float64)timebase.numer);
}

static Float64 OpenSoundcardHostTicksPerFrame(void) {
  const UInt64 ticks_per_second = OpenSoundcardHostTicksForSeconds(1.0);
  if (ticks_per_second == 0) {
    return 1.0;
  }

  return (Float64)ticks_per_second / OpenSoundcardActiveSampleRate();
}

static AudioStreamBasicDescription OpenSoundcardStreamFormat(void) {
  const UInt32 channel_count = OpenSoundcardActiveChannelCount();
  AudioStreamBasicDescription format;
  memset(&format, 0, sizeof(format));
  format.mSampleRate = OpenSoundcardActiveSampleRate();
  format.mFormatID = kAudioFormatLinearPCM;
  format.mFormatFlags = kAudioFormatFlagIsFloat |
                        kAudioFormatFlagsNativeEndian |
                        kAudioFormatFlagIsPacked;
  format.mBytesPerPacket = sizeof(Float32) * channel_count;
  format.mFramesPerPacket = 1;
  format.mBytesPerFrame = sizeof(Float32) * channel_count;
  format.mChannelsPerFrame = channel_count;
  format.mBitsPerChannel = 32;
  return format;
}

static AudioStreamRangedDescription OpenSoundcardRangedStreamFormat(void) {
  AudioStreamRangedDescription ranged_format;
  ranged_format.mFormat = OpenSoundcardStreamFormat();
  ranged_format.mSampleRateRange.mMinimum = OpenSoundcardActiveSampleRate();
  ranged_format.mSampleRateRange.mMaximum = OpenSoundcardActiveSampleRate();
  return ranged_format;
}

static OSStatus OpenSoundcardCopyFixedProperty(UInt32 data_size,
                                               UInt32 *out_data_size,
                                               void *out_data,
                                               const void *source,
                                               UInt32 source_size) {
  if (out_data_size == NULL || out_data == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  *out_data_size = source_size;
  if (data_size < source_size) {
    return kAudioHardwareBadPropertySizeError;
  }

  memcpy(out_data, source, source_size);
  return kAudioHardwareNoError;
}

static OSStatus OpenSoundcardCopyUInt32(UInt32 data_size, UInt32 *out_data_size,
                                        void *out_data, UInt32 value) {
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        &value, sizeof(value));
}

static OSStatus OpenSoundcardCopyFloat64(UInt32 data_size,
                                         UInt32 *out_data_size, void *out_data,
                                         Float64 value) {
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        &value, sizeof(value));
}

static OSStatus OpenSoundcardCopyObjectID(UInt32 data_size,
                                          UInt32 *out_data_size, void *out_data,
                                          AudioObjectID value) {
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        &value, sizeof(value));
}

static OSStatus OpenSoundcardCopyCFString(UInt32 data_size,
                                          UInt32 *out_data_size, void *out_data,
                                          const char *value) {
  if (out_data_size == NULL || out_data == NULL || value == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  *out_data_size = sizeof(CFStringRef);
  if (data_size < sizeof(CFStringRef)) {
    return kAudioHardwareBadPropertySizeError;
  }

  CFStringRef string =
      CFStringCreateWithCString(NULL, value, kCFStringEncodingUTF8);
  if (string == NULL) {
    return kAudioHardwareUnspecifiedError;
  }

  *((CFStringRef *)out_data) = string;
  return kAudioHardwareNoError;
}

static OSStatus OpenSoundcardCopyDeviceList(UInt32 data_size,
                                            UInt32 *out_data_size,
                                            void *out_data) {
  const AudioObjectID devices[] = {OPENSOUNDCARD_DEVICE_OBJECT_ID};
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        devices, sizeof(devices));
}

static OSStatus OpenSoundcardCopyStreamList(UInt32 data_size,
                                            UInt32 *out_data_size,
                                            void *out_data,
                                            AudioObjectPropertyScope scope) {
  if (out_data_size == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  AudioObjectID streams[2];
  UInt32 stream_count = 0;

  if (OpenSoundcardScopeExposesInputStream(scope)) {
    streams[stream_count] = OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID;
    stream_count += 1;
  }

  if (OpenSoundcardScopeExposesOutputStream(scope)) {
    streams[stream_count] = OPENSOUNDCARD_OUTPUT_STREAM_OBJECT_ID;
    stream_count += 1;
  }

  if (stream_count > 0) {
    return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                          streams,
                                          sizeof(AudioObjectID) * stream_count);
  }

  *out_data_size = 0;
  return kAudioHardwareNoError;
}

static OSStatus OpenSoundcardCopyEmptyObjectList(UInt32 data_size,
                                                 UInt32 *out_data_size,
                                                 void *out_data) {
  (void)data_size;
  (void)out_data;
  if (out_data_size == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  *out_data_size = 0;
  return kAudioHardwareNoError;
}

static OSStatus OpenSoundcardCopyDeviceForUID(UInt32 qualifier_data_size,
                                              const void *qualifier_data,
                                              UInt32 data_size,
                                              UInt32 *out_data_size,
                                              void *out_data) {
  AudioObjectID device_id = kAudioObjectUnknown;

  if (qualifier_data_size == sizeof(CFStringRef) && qualifier_data != NULL) {
    CFStringRef uid = *((const CFStringRef *)qualifier_data);
    if (uid != NULL && CFStringCompare(uid, CFSTR(OPENSOUNDCARD_DEVICE_UID),
                                       0) == kCFCompareEqualTo) {
      device_id = OPENSOUNDCARD_DEVICE_OBJECT_ID;
    }
  }

  return OpenSoundcardCopyObjectID(data_size, out_data_size, out_data,
                                   device_id);
}

static OSStatus
OpenSoundcardCopyPreferredStereoChannels(UInt32 data_size,
                                         UInt32 *out_data_size, void *out_data,
                                         AudioObjectPropertyScope scope) {
  if (!OpenSoundcardIsInputScope(scope) &&
      !OpenSoundcardScopeExposesOutputStream(scope)) {
    return kAudioHardwareUnknownPropertyError;
  }

  const UInt32 channels[] = {1, 2};
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        channels, sizeof(channels));
}

static OSStatus OpenSoundcardCopyAvailableSampleRates(UInt32 data_size,
                                                      UInt32 *out_data_size,
                                                      void *out_data) {
  const AudioValueRange rates[] = {{
      .mMinimum = OpenSoundcardActiveSampleRate(),
      .mMaximum = OpenSoundcardActiveSampleRate(),
  }};
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        rates, sizeof(rates));
}

static OSStatus OpenSoundcardCopyStreamFormat(UInt32 data_size,
                                              UInt32 *out_data_size,
                                              void *out_data) {
  const AudioStreamBasicDescription format = OpenSoundcardStreamFormat();
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        &format, sizeof(format));
}

static OSStatus OpenSoundcardCopyAvailableStreamFormats(UInt32 data_size,
                                                        UInt32 *out_data_size,
                                                        void *out_data) {
  const AudioStreamRangedDescription format = OpenSoundcardRangedStreamFormat();
  return OpenSoundcardCopyFixedProperty(data_size, out_data_size, out_data,
                                        &format, sizeof(format));
}

static UInt32 OpenSoundcardDeviceRunning(void) {
  return atomic_load_explicit(&g_device.running_client_count,
                              memory_order_relaxed) > 0
             ? 1
             : 0;
}

static void OpenSoundcardClosePcmBridge(void) {
  if (g_device.pcm_bridge_fd >= 0) {
    close(g_device.pcm_bridge_fd);
    g_device.pcm_bridge_fd = -1;
  }

  g_device.pcm_bridge_pending_bytes = 0;
}

static void OpenSoundcardCloseOutputPcmBridge(void) {
  if (g_device.output_pcm_bridge_fd >= 0) {
    close(g_device.output_pcm_bridge_fd);
    g_device.output_pcm_bridge_fd = -1;
  }
  g_device.output_pending_bytes = 0;
}

static bool OpenSoundcardEnsureBridgeFifo(const char *name) {
  if (g_device.bridge_dir_fd < 0) {
    return false;
  }
  if (mkfifoat(g_device.bridge_dir_fd, name, 0600) != 0 && errno != EEXIST) {
    return false;
  }

  struct stat status;
  if (fstatat(g_device.bridge_dir_fd, name, &status, AT_SYMLINK_NOFOLLOW) !=
      0) {
    return false;
  }
  return S_ISFIFO(status.st_mode) &&
         OpenSoundcardBridgeFileOwnerAllowed(status.st_uid);
}

static void OpenSoundcardEnsurePcmBridgeOpen(void) {
  if (g_device.pcm_bridge_fd >= 0) {
    return;
  }

  if (!OpenSoundcardEnsureBridgeFifo(OPENSOUNDCARD_BRIDGE_PCM_NAME)) {
    return;
  }

  const int fd = openat(g_device.bridge_dir_fd, OPENSOUNDCARD_BRIDGE_PCM_NAME,
                        O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
  if (fd < 0) {
    return;
  }

  g_device.pcm_bridge_fd = fd;
  g_device.pcm_bridge_pending_bytes = 0;
}

static void OpenSoundcardEnsureOutputPcmBridgeOpen(void) {
  if (g_device.output_pcm_bridge_fd >= 0 ||
      !OpenSoundcardProtocolHasOutput(g_device.protocol_profile)) {
    return;
  }

  if (!OpenSoundcardEnsureBridgeFifo(
          OPENSOUNDCARD_BRIDGE_OUTPUT_PCM_NAME)) {
    return;
  }

  const int fd = openat(g_device.bridge_dir_fd,
                        OPENSOUNDCARD_BRIDGE_OUTPUT_PCM_NAME,
                        O_WRONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW);
  if (fd < 0) {
    return;
  }

  if (fcntl(fd, F_SETNOSIGPIPE, 1) != 0) {
    close(fd);
    return;
  }
  g_device.output_pcm_bridge_fd = fd;
}

/* At 128 channels a single 256-frame mix is 128 KiB. Keep unwritten bytes
 * across wakeups, including partial frames, until the FIFO has room again. */
static void OpenSoundcardFlushOutputPcmBridge(void) {
  const uint8_t *bytes = (const uint8_t *)g_device.output_samples;
  while (g_device.output_pending_bytes > 0) {
    const ssize_t written = write(g_device.output_pcm_bridge_fd,
                                  bytes + g_device.output_offset,
                                  g_device.output_pending_bytes);
    if (written > 0) {
      g_device.output_offset += (size_t)written;
      g_device.output_pending_bytes -= (size_t)written;
      continue;
    }
    if (written < 0 && errno == EINTR) {
      continue;
    }
    if (written < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
      return;
    }
    OpenSoundcardCloseOutputPcmBridge();
    return;
  }
}

static void OpenSoundcardCommitPcmBridgeFrames(bool running) {
  const size_t channels = OpenSoundcardActiveChannelCount();
  const size_t frame_bytes = channels * sizeof(Float32);
  const size_t full_frames = g_device.pcm_bridge_pending_bytes / frame_bytes;

  /* Finish a split frame to keep alignment, even if it began while idle. */
  const size_t skip = g_device.discard_partial_frame ? 1 : 0;
  if (running && full_frames > skip) {
    osc_engine_write_interleaved(g_device.engine,
                                 g_device.pcm_bridge_samples + skip * channels,
                                 (uint32_t)(full_frames - skip));
  }

  const size_t full_bytes = full_frames * frame_bytes;
  g_device.pcm_bridge_pending_bytes -= full_bytes;
  g_device.discard_partial_frame =
      g_device.pcm_bridge_pending_bytes > 0 &&
      (!running || (full_frames == 0 && g_device.discard_partial_frame));
  if (full_frames > 0 && g_device.pcm_bridge_pending_bytes > 0) {
    memmove((uint8_t *)g_device.pcm_bridge_samples,
            ((uint8_t *)g_device.pcm_bridge_samples) + full_bytes,
            g_device.pcm_bridge_pending_bytes);
  }
}

static void OpenSoundcardDrainPcmBridge(bool discard) {
  if (g_device.engine == NULL) {
    return;
  }

  OpenSoundcardEnsurePcmBridgeOpen();
  if (g_device.pcm_bridge_fd < 0) {
    return;
  }

  uint8_t *bridge_bytes = (uint8_t *)g_device.pcm_bridge_samples;

  for (UInt32 reads = 0; reads < OPENSOUNDCARD_BRIDGE_DRAIN_READ_LIMIT;
       reads += 1) {
    const bool running = !discard && OpenSoundcardDeviceRunning() != 0;
    if (g_device.pcm_bridge_pending_bytes == 0) {
      g_device.discard_partial_frame = false;
    }

    const size_t free_bytes =
        OPENSOUNDCARD_BRIDGE_READ_BYTES - g_device.pcm_bridge_pending_bytes;
    const ssize_t bytes_read =
        read(g_device.pcm_bridge_fd,
             bridge_bytes + g_device.pcm_bridge_pending_bytes, free_bytes);

    if (bytes_read > 0) {
      g_device.pcm_bridge_pending_bytes += (size_t)bytes_read;
      OpenSoundcardCommitPcmBridgeFrames(running);
      continue;
    }

    if (bytes_read == 0) {
      /* A new writer starts on a frame boundary. */
      g_device.pcm_bridge_pending_bytes = 0;
      break;
    }
    if (errno == EAGAIN || errno == EWOULDBLOCK) {
      break;
    }

    if (errno == EINTR) {
      continue;
    }

    OpenSoundcardClosePcmBridge();
    break;
  }
}

static void OpenSoundcardPublishStatus(void) {
  OscStatusSnapshot snapshot;
  OscStatusSnapshot output_snapshot;
  if (g_device.engine != NULL) {
    osc_engine_get_status(g_device.engine, &snapshot);
  } else {
    memset(&snapshot, 0, sizeof(snapshot));
  }
  if (g_device.output_engine != NULL) {
    osc_engine_get_status(g_device.output_engine, &output_snapshot);
  } else {
    memset(&output_snapshot, 0, sizeof(output_snapshot));
  }

  snapshot.sample_rate = OpenSoundcardActiveSampleRate();
  snapshot.channel_count = OpenSoundcardActiveChannelCount();
  /* The manager compares this with its selected buffer size, so report the
   * configured IO buffer, not the internal ring capacity. */
  snapshot.capacity_frames = OpenSoundcardActiveBufferFrames();
  snapshot.protocol_profile = OpenSoundcardFFIProfile(g_device.protocol_profile);
  snapshot.input_channel_count = OpenSoundcardActiveChannelCount();
  snapshot.output_channel_count = OpenSoundcardActiveOutputChannelCount();
  snapshot.tx_packet_count = output_snapshot.packet_count;
  snapshot.tx_underrun_count = output_snapshot.overrun_count;

  const bool running = OpenSoundcardDeviceRunning() != 0;
  if (!running) {
    snapshot.state = Stopped;
  }

  if (g_device.bridge_dir_fd >= 0) {
    (void)OpenSoundcardWriteFileAtomically(g_device.bridge_dir_fd,
                                           OPENSOUNDCARD_BRIDGE_STATUS_NAME,
                                           &snapshot, sizeof(snapshot));
  }
}

static void OpenSoundcardFillDemoTone(Float32 *output, UInt32 frame_count) {
  const UInt32 channel_count = OpenSoundcardActiveChannelCount();
  const size_t sample_count = (size_t)frame_count * (size_t)channel_count;
  memset(output, 0, sample_count * sizeof(Float32));

  const Float64 amplitude = 0.16;
  const Float64 frequency = 440.0;
  const Float64 phase_step =
      (2.0 * M_PI * frequency) / OpenSoundcardActiveSampleRate();
  Float64 phase = g_device.demo_tone_phase;

  for (UInt32 frame = 0; frame < frame_count; frame += 1) {
    const Float32 sample = (Float32)(sin(phase) * amplitude);
    const size_t offset = (size_t)frame * (size_t)channel_count;
    output[offset] = sample;
    output[offset + 1] = sample;

    phase += phase_step;
    if (phase >= 2.0 * M_PI) {
      phase -= 2.0 * M_PI;
    }
  }

  g_device.demo_tone_phase = phase;
}

static void OpenSoundcardPumpDemoTone(void) {
  if (g_device.engine == NULL || OpenSoundcardDeviceRunning() == 0) {
    return;
  }
  OscStatusSnapshot snapshot;
  osc_engine_get_status(g_device.engine, &snapshot);
  const UInt64 queued = snapshot.write_index - snapshot.read_index;
  if (queued >= snapshot.capacity_frames) {
    return;
  }
  const UInt32 free_frames = snapshot.capacity_frames - (UInt32)queued;
  const UInt32 frame_count =
      free_frames < OPENSOUNDCARD_BRIDGE_READ_FRAMES
          ? free_frames
          : OPENSOUNDCARD_BRIDGE_READ_FRAMES;
  OpenSoundcardFillDemoTone(g_device.pcm_bridge_samples, frame_count);
  osc_engine_write_interleaved(g_device.engine, g_device.pcm_bridge_samples,
                               frame_count);
}

static void OpenSoundcardDrainOutputEngine(void) {
  if (g_device.output_engine == NULL) {
    return;
  }
  if (g_device.output_pending_bytes > 0) {
    OpenSoundcardFlushOutputPcmBridge();
    if (g_device.output_pending_bytes > 0) {
      return;
    }
  }
  OscStatusSnapshot snapshot;
  osc_engine_get_status(g_device.output_engine, &snapshot);
  const UInt64 queued = snapshot.write_index - snapshot.read_index;
  if (queued == 0) {
    return;
  }
  const UInt32 frame_count =
      queued < OPENSOUNDCARD_BRIDGE_READ_FRAMES
          ? (UInt32)queued
          : OPENSOUNDCARD_BRIDGE_READ_FRAMES;
  const UInt32 frames_read = osc_engine_read_interleaved(
      g_device.output_engine, g_device.output_samples, frame_count);
  OpenSoundcardEnsureOutputPcmBridgeOpen();
  if (g_device.output_pcm_bridge_fd < 0) {
    return;
  }
  g_device.output_offset = 0;
  g_device.output_pending_bytes =
      (size_t)frames_read * OpenSoundcardActiveOutputChannelCount() *
      sizeof(Float32);
  OpenSoundcardFlushOutputPcmBridge();
}

static void *OpenSoundcardBridgeThread(void *context) {
  (void)context;
  const UInt64 interval =
      OpenSoundcardHostTicksForSeconds(OPENSOUNDCARD_STATUS_INTERVAL_SECONDS);
  UInt64 next_status = 0;
  while (!atomic_load_explicit(&g_device.bridge_stop,
                               memory_order_relaxed)) {
    const UInt64 now = mach_absolute_time();
    if (now >= next_status) {
      next_status = now + interval;
      (void)OpenSoundcardRefreshBridgeDirectory();
      const OpenSoundcardRuntimeConfig config =
          OpenSoundcardLoadRuntimeConfig(false);
      atomic_store_explicit(&g_device.demo_tone_enabled,
                            config.demo_tone_enabled, memory_order_relaxed);
      OpenSoundcardPublishStatus();
    }

    const bool demo = atomic_load_explicit(&g_device.demo_tone_enabled,
                                           memory_order_relaxed) &&
                      OpenSoundcardDeviceRunning() != 0;
    /* The producer finishes any in-flight write and drains the idle FIFO
     * before publishing the first index of the new session. */
    if (atomic_load(&g_device.input_discard_before) ==
        OPENSOUNDCARD_INPUT_RESET_PENDING) {
      OpenSoundcardDrainPcmBridge(true);
      OscStatusSnapshot snapshot;
      osc_engine_get_status(g_device.engine, &snapshot);
      g_device.discard_partial_frame = g_device.pcm_bridge_pending_bytes > 0;
      atomic_store(&g_device.input_discard_before, snapshot.write_index);
    } else if (demo) {
      g_device.pcm_bridge_pending_bytes = 0;
      OpenSoundcardPumpDemoTone();
    } else {
      OpenSoundcardDrainPcmBridge(false);
    }
    OpenSoundcardDrainOutputEngine();

    /* An 8 KiB FIFO holds only 167 us of 128-channel PCM at 96 kHz.
     * Wake on pipe readiness. The 1 ms timeout also checks for new mixes. */
    struct pollfd pipes[] = {
        {.fd = demo ? -1 : g_device.pcm_bridge_fd, .events = POLLIN},
        {.fd = g_device.output_pending_bytes ? g_device.output_pcm_bridge_fd
                                             : -1,
         .events = POLLOUT},
    };
    (void)poll(pipes, 2, 1);
  }
  OpenSoundcardPublishStatus();
  return NULL;
}

bool OpenSoundcardDeviceInitialize(void) {
  if (g_device.initialized) {
    return true;
  }

  g_device.bridge_owner_known =
      OpenSoundcardLoadBridgeOwner(&g_device.bridge_owner_uid);
  (void)OpenSoundcardRefreshBridgeDirectory();
  const OpenSoundcardRuntimeConfig config =
      OpenSoundcardLoadRuntimeConfig(true);
  g_device.protocol_profile = config.protocol_profile;
  g_device.sample_rate = OpenSoundcardSampleRateForConfig(&config);
  g_device.channel_count =
      config.protocol_profile == OPENSOUNDCARD_PROTOCOL_ACE_CLASSIC
          ? OPENSOUNDCARD_DEFAULT_CHANNEL_COUNT
          : config.channel_count;
  g_device.buffer_frames = config.buffer_frames;

  const UInt32 ring_frames =
      g_device.buffer_frames * OPENSOUNDCARD_RING_PERIOD_COUNT;
  g_device.engine = osc_engine_create(OpenSoundcardActiveChannelCount(),
                                      ring_frames,
                                      OpenSoundcardActiveSampleRate());
  if (g_device.engine == NULL) {
    return false;
  }
  if (OpenSoundcardProtocolHasOutput(g_device.protocol_profile)) {
    g_device.output_engine =
        osc_engine_create(OpenSoundcardActiveOutputChannelCount(), ring_frames,
                          OpenSoundcardActiveSampleRate());
    if (g_device.output_engine == NULL) {
      osc_engine_destroy(g_device.engine);
      g_device.engine = NULL;
      return false;
    }
  }

  atomic_store_explicit(&g_device.running_client_count, 0,
                        memory_order_relaxed);
  atomic_store(&g_device.input_discard_before, 0);
  atomic_store_explicit(&g_device.demo_tone_enabled, config.demo_tone_enabled,
                        memory_order_relaxed);
  atomic_store_explicit(&g_device.bridge_stop, false, memory_order_relaxed);
  g_device.host_time_anchor = mach_absolute_time();
  g_device.host_ticks_per_frame = OpenSoundcardHostTicksPerFrame();
  g_device.clock_seed = 1;
  g_device.demo_tone_phase = 0.0;
  g_device.initialized = true;
  if (pthread_create(&g_device.bridge_thread, NULL,
                     OpenSoundcardBridgeThread, NULL) != 0) {
    g_device.initialized = false;
    osc_engine_destroy(g_device.output_engine);
    osc_engine_destroy(g_device.engine);
    g_device.output_engine = NULL;
    g_device.engine = NULL;
    return false;
  }
  g_device.bridge_thread_started = true;
  return true;
}

void OpenSoundcardDeviceDestroy(void) {
  atomic_store_explicit(&g_device.bridge_stop, true, memory_order_relaxed);
  if (g_device.bridge_thread_started) {
    (void)pthread_join(g_device.bridge_thread, NULL);
    g_device.bridge_thread_started = false;
  }
  OpenSoundcardClosePcmBridge();
  OpenSoundcardCloseOutputPcmBridge();

  if (g_device.engine != NULL) {
    osc_engine_destroy(g_device.engine);
    g_device.engine = NULL;
  }
  if (g_device.output_engine != NULL) {
    osc_engine_destroy(g_device.output_engine);
    g_device.output_engine = NULL;
  }

  atomic_store_explicit(&g_device.running_client_count, 0,
                        memory_order_relaxed);
  atomic_store_explicit(&g_device.demo_tone_enabled, false,
                        memory_order_relaxed);
  g_device.initialized = false;
  OpenSoundcardPublishStatus();
  OpenSoundcardCloseBridgeDirectory();
}

Boolean
OpenSoundcardDeviceHasProperty(AudioObjectID object_id,
                               const AudioObjectPropertyAddress *address) {
  if (address == NULL || !OpenSoundcardObjectExists(object_id) ||
      !OpenSoundcardIsMainElement(address->mElement)) {
    return false;
  }

  switch (object_id) {
  case kAudioObjectPlugInObject:
    if (!OpenSoundcardIsGlobalScope(address->mScope)) {
      return false;
    }
    switch (address->mSelector) {
    case kAudioObjectPropertyBaseClass:
    case kAudioObjectPropertyClass:
    case kAudioObjectPropertyOwner:
    case kAudioObjectPropertyOwnedObjects:
    case kAudioPlugInPropertyBundleID:
    case kAudioPlugInPropertyDeviceList:
    case kAudioPlugInPropertyTranslateUIDToDevice:
      return true;
    default:
      return false;
    }

  case OPENSOUNDCARD_DEVICE_OBJECT_ID:
    switch (address->mSelector) {
    case kAudioObjectPropertyBaseClass:
    case kAudioObjectPropertyClass:
    case kAudioObjectPropertyOwner:
    case kAudioObjectPropertyName:
    case kAudioObjectPropertyModelName:
    case kAudioObjectPropertyManufacturer:
    case kAudioDevicePropertyDeviceUID:
    case kAudioDevicePropertyModelUID:
    case kAudioDevicePropertyTransportType:
    case kAudioDevicePropertyRelatedDevices:
    case kAudioDevicePropertyClockDomain:
    case kAudioDevicePropertyDeviceIsAlive:
    case kAudioDevicePropertyDeviceIsRunning:
    case kAudioDevicePropertyDeviceCanBeDefaultDevice:
    case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
    case kAudioDevicePropertyLatency:
    case kAudioObjectPropertyControlList:
    case kAudioDevicePropertySafetyOffset:
    case kAudioDevicePropertyNominalSampleRate:
    case kAudioDevicePropertyAvailableNominalSampleRates:
    case kAudioDevicePropertyIsHidden:
    case OpenSoundcardWantsControlsRestored:
    case OpenSoundcardWantsStreamFormatsRestored:
    case kAudioDevicePropertyZeroTimeStampPeriod:
    case kAudioDevicePropertyClockAlgorithm:
    case kAudioDevicePropertyClockIsStable:
      return true;
    case kAudioObjectPropertyOwnedObjects:
      return OpenSoundcardIsGlobalScope(address->mScope);
    case kAudioDevicePropertyStreams:
      return OpenSoundcardIsGlobalScope(address->mScope) ||
             address->mScope == kAudioObjectPropertyScopeInput ||
             address->mScope == kAudioObjectPropertyScopeOutput;
    case kAudioDevicePropertyPreferredChannelsForStereo:
      return OpenSoundcardIsInputScope(address->mScope) ||
             OpenSoundcardScopeExposesOutputStream(address->mScope);
    default:
      return false;
    }

  case OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID:
  case OPENSOUNDCARD_OUTPUT_STREAM_OBJECT_ID:
    if (!OpenSoundcardIsGlobalScope(address->mScope)) {
      return false;
    }
    switch (address->mSelector) {
    case kAudioObjectPropertyBaseClass:
    case kAudioObjectPropertyClass:
    case kAudioObjectPropertyOwner:
    case kAudioObjectPropertyName:
    case kAudioObjectPropertyOwnedObjects:
    case kAudioStreamPropertyIsActive:
    case kAudioStreamPropertyDirection:
    case kAudioStreamPropertyTerminalType:
    case kAudioStreamPropertyStartingChannel:
    case kAudioStreamPropertyLatency:
    case kAudioStreamPropertyVirtualFormat:
    case kAudioStreamPropertyAvailableVirtualFormats:
    case kAudioStreamPropertyPhysicalFormat:
    case kAudioStreamPropertyAvailablePhysicalFormats:
      return true;
    default:
      return false;
    }

  default:
    return false;
  }
}

OSStatus
OpenSoundcardDeviceIsPropertySettable(AudioObjectID object_id,
                                      const AudioObjectPropertyAddress *address,
                                      Boolean *out_is_settable) {
  if (out_is_settable == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  if (!OpenSoundcardDeviceHasProperty(object_id, address)) {
    return OpenSoundcardObjectExists(object_id)
               ? kAudioHardwareUnknownPropertyError
               : kAudioHardwareBadObjectError;
  }

  *out_is_settable = false;
  return kAudioHardwareNoError;
}

OSStatus OpenSoundcardDeviceGetPropertyDataSize(
    AudioObjectID object_id, const AudioObjectPropertyAddress *address,
    UInt32 qualifier_data_size, const void *qualifier_data,
    UInt32 *out_data_size) {
  (void)qualifier_data_size;
  (void)qualifier_data;

  if (out_data_size == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  if (!OpenSoundcardDeviceHasProperty(object_id, address)) {
    return OpenSoundcardObjectExists(object_id)
               ? kAudioHardwareUnknownPropertyError
               : kAudioHardwareBadObjectError;
  }

  switch (address->mSelector) {
  case kAudioObjectPropertyName:
  case kAudioObjectPropertyModelName:
  case kAudioObjectPropertyManufacturer:
  case kAudioPlugInPropertyBundleID:
  case kAudioDevicePropertyDeviceUID:
  case kAudioDevicePropertyModelUID:
    *out_data_size = sizeof(CFStringRef);
    return kAudioHardwareNoError;

  case kAudioPlugInPropertyDeviceList:
  case kAudioDevicePropertyRelatedDevices:
    *out_data_size = sizeof(AudioObjectID);
    return kAudioHardwareNoError;

  case kAudioObjectPropertyOwnedObjects:
    if (object_id == kAudioObjectPlugInObject) {
      *out_data_size = sizeof(AudioObjectID);
    } else if (object_id == OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID ||
               object_id == OPENSOUNDCARD_OUTPUT_STREAM_OBJECT_ID) {
      *out_data_size = 0;
    } else if (OpenSoundcardScopeExposesOutputStream(address->mScope)) {
      *out_data_size = sizeof(AudioObjectID) * 2;
    } else {
      *out_data_size = sizeof(AudioObjectID);
    }
    return kAudioHardwareNoError;

  case kAudioDevicePropertyStreams:
    if (OpenSoundcardScopeExposesInputStream(address->mScope) &&
        OpenSoundcardScopeExposesOutputStream(address->mScope)) {
      *out_data_size = sizeof(AudioObjectID) * 2;
    } else if (OpenSoundcardScopeExposesInputStream(address->mScope) ||
               OpenSoundcardScopeExposesOutputStream(address->mScope)) {
      *out_data_size = sizeof(AudioObjectID);
    } else {
      *out_data_size = 0;
    }
    return kAudioHardwareNoError;

  case kAudioObjectPropertyControlList:
    *out_data_size = 0;
    return kAudioHardwareNoError;

  case kAudioDevicePropertyNominalSampleRate:
    *out_data_size = sizeof(Float64);
    return kAudioHardwareNoError;

  case kAudioDevicePropertyAvailableNominalSampleRates:
    *out_data_size = sizeof(AudioValueRange);
    return kAudioHardwareNoError;

  case kAudioDevicePropertyPreferredChannelsForStereo:
    if (!OpenSoundcardIsInputScope(address->mScope) &&
        !OpenSoundcardScopeExposesOutputStream(address->mScope)) {
      return kAudioHardwareUnknownPropertyError;
    }
    *out_data_size = sizeof(UInt32) * 2;
    return kAudioHardwareNoError;

  case kAudioStreamPropertyVirtualFormat:
  case kAudioStreamPropertyPhysicalFormat:
    *out_data_size = sizeof(AudioStreamBasicDescription);
    return kAudioHardwareNoError;

  case kAudioStreamPropertyAvailableVirtualFormats:
  case kAudioStreamPropertyAvailablePhysicalFormats:
    *out_data_size = sizeof(AudioStreamRangedDescription);
    return kAudioHardwareNoError;

  default:
    *out_data_size = sizeof(UInt32);
    return kAudioHardwareNoError;
  }
}

OSStatus OpenSoundcardDeviceGetPropertyData(
    AudioObjectID object_id, const AudioObjectPropertyAddress *address,
    UInt32 qualifier_data_size, const void *qualifier_data, UInt32 data_size,
    UInt32 *out_data_size, void *out_data) {
  if (!OpenSoundcardDeviceHasProperty(object_id, address)) {
    return OpenSoundcardObjectExists(object_id)
               ? kAudioHardwareUnknownPropertyError
               : kAudioHardwareBadObjectError;
  }

  switch (object_id) {
  case kAudioObjectPlugInObject:
    switch (address->mSelector) {
    case kAudioObjectPropertyBaseClass:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioObjectClassID);
    case kAudioObjectPropertyClass:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioPlugInClassID);
    case kAudioObjectPropertyOwner:
      return OpenSoundcardCopyObjectID(data_size, out_data_size, out_data,
                                       kAudioObjectUnknown);
    case kAudioObjectPropertyOwnedObjects:
    case kAudioPlugInPropertyDeviceList:
      return OpenSoundcardCopyDeviceList(data_size, out_data_size, out_data);
    case kAudioPlugInPropertyBundleID:
      return OpenSoundcardCopyCFString(data_size, out_data_size, out_data,
                                       "org.opensoundcard.coreaudio.driver");
    case kAudioPlugInPropertyTranslateUIDToDevice:
      return OpenSoundcardCopyDeviceForUID(qualifier_data_size, qualifier_data,
                                           data_size, out_data_size, out_data);
    default:
      return kAudioHardwareUnknownPropertyError;
    }

  case OPENSOUNDCARD_DEVICE_OBJECT_ID:
    switch (address->mSelector) {
    case kAudioObjectPropertyBaseClass:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioObjectClassID);
    case kAudioObjectPropertyClass:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioDeviceClassID);
    case kAudioObjectPropertyOwner:
      return OpenSoundcardCopyObjectID(data_size, out_data_size, out_data,
                                       kAudioObjectPlugInObject);
    case kAudioObjectPropertyName:
    case kAudioObjectPropertyModelName:
      return OpenSoundcardCopyCFString(data_size, out_data_size, out_data,
                                       OPENSOUNDCARD_DEVICE_NAME);
    case kAudioObjectPropertyManufacturer:
      return OpenSoundcardCopyCFString(data_size, out_data_size, out_data,
                                       OPENSOUNDCARD_MANUFACTURER_NAME);
    case kAudioObjectPropertyOwnedObjects:
    case kAudioDevicePropertyStreams:
      return OpenSoundcardCopyStreamList(data_size, out_data_size, out_data,
                                         address->mScope);
    case kAudioObjectPropertyControlList:
      return OpenSoundcardCopyEmptyObjectList(data_size, out_data_size,
                                              out_data);
    case kAudioDevicePropertyDeviceUID:
      return OpenSoundcardCopyCFString(data_size, out_data_size, out_data,
                                       OPENSOUNDCARD_DEVICE_UID);
    case kAudioDevicePropertyModelUID:
      return OpenSoundcardCopyCFString(data_size, out_data_size, out_data,
                                       OPENSOUNDCARD_MODEL_UID);
    case kAudioDevicePropertyTransportType:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioDeviceTransportTypeVirtual);
    case kAudioDevicePropertyRelatedDevices:
      return OpenSoundcardCopyDeviceList(data_size, out_data_size, out_data);
    case kAudioDevicePropertyClockDomain:
    case kAudioDevicePropertySafetyOffset:
    case kAudioDevicePropertyIsHidden:
    case OpenSoundcardWantsControlsRestored:
    case OpenSoundcardWantsStreamFormatsRestored:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data, 0);
    case kAudioDevicePropertyLatency:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     OpenSoundcardActiveBufferFrames());
    case kAudioDevicePropertyDeviceIsAlive:
    case kAudioDevicePropertyClockIsStable:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data, 1);
    case kAudioDevicePropertyDeviceIsRunning:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     OpenSoundcardDeviceRunning());
    case kAudioDevicePropertyDeviceCanBeDefaultDevice:
      return OpenSoundcardCopyUInt32(
          data_size, out_data_size, out_data,
          (OpenSoundcardIsInputScope(address->mScope) ||
           OpenSoundcardScopeExposesOutputStream(address->mScope))
              ? 1
              : 0);
    case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data, 0);
    case kAudioDevicePropertyNominalSampleRate:
      return OpenSoundcardCopyFloat64(data_size, out_data_size, out_data,
                                      OpenSoundcardActiveSampleRate());
    case kAudioDevicePropertyAvailableNominalSampleRates:
      return OpenSoundcardCopyAvailableSampleRates(data_size, out_data_size,
                                                   out_data);
    case kAudioDevicePropertyPreferredChannelsForStereo:
      return OpenSoundcardCopyPreferredStereoChannels(
          data_size, out_data_size, out_data, address->mScope);
    case kAudioDevicePropertyZeroTimeStampPeriod:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     OPENSOUNDCARD_ZERO_TIMESTAMP_PERIOD);
    case kAudioDevicePropertyClockAlgorithm:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioDeviceClockAlgorithmRaw);
    default:
      return kAudioHardwareUnknownPropertyError;
    }

  case OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID:
  case OPENSOUNDCARD_OUTPUT_STREAM_OBJECT_ID:
    switch (address->mSelector) {
    case kAudioObjectPropertyBaseClass:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioObjectClassID);
    case kAudioObjectPropertyClass:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     kAudioStreamClassID);
    case kAudioObjectPropertyOwner:
      return OpenSoundcardCopyObjectID(data_size, out_data_size, out_data,
                                       OPENSOUNDCARD_DEVICE_OBJECT_ID);
    case kAudioObjectPropertyName:
      return OpenSoundcardCopyCFString(
          data_size, out_data_size, out_data,
          object_id == OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID
              ? "OpenSoundcard Input Stream"
              : "OpenSoundcard Output Stream");
    case kAudioObjectPropertyOwnedObjects:
      return OpenSoundcardCopyEmptyObjectList(data_size, out_data_size,
                                              out_data);
    case kAudioStreamPropertyIsActive:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data, 1);
    case kAudioStreamPropertyDirection:
      return OpenSoundcardCopyUInt32(
          data_size, out_data_size, out_data,
          object_id == OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID ? 1 : 0);
    case kAudioStreamPropertyTerminalType:
      return OpenSoundcardCopyUInt32(
          data_size, out_data_size, out_data,
          object_id == OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID
              ? kAudioStreamTerminalTypeMicrophone
              : kAudioStreamTerminalTypeSpeaker);
    case kAudioStreamPropertyStartingChannel:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data, 1);
    case kAudioStreamPropertyLatency:
      return OpenSoundcardCopyUInt32(data_size, out_data_size, out_data,
                                     OpenSoundcardActiveBufferFrames());
    case kAudioStreamPropertyVirtualFormat:
    case kAudioStreamPropertyPhysicalFormat:
      return OpenSoundcardCopyStreamFormat(data_size, out_data_size, out_data);
    case kAudioStreamPropertyAvailableVirtualFormats:
    case kAudioStreamPropertyAvailablePhysicalFormats:
      return OpenSoundcardCopyAvailableStreamFormats(data_size, out_data_size,
                                                     out_data);
    default:
      return kAudioHardwareUnknownPropertyError;
    }

  default:
    return kAudioHardwareBadObjectError;
  }
}

OSStatus
OpenSoundcardDeviceSetPropertyData(AudioObjectID object_id,
                                   const AudioObjectPropertyAddress *address,
                                   UInt32 data_size, const void *data) {
  (void)data_size;
  (void)data;

  if (!OpenSoundcardDeviceHasProperty(object_id, address)) {
    return OpenSoundcardObjectExists(object_id)
               ? kAudioHardwareUnknownPropertyError
               : kAudioHardwareBadObjectError;
  }

  return kAudioHardwareIllegalOperationError;
}

OSStatus OpenSoundcardDeviceStartIO(AudioObjectID device_object_id,
                                    UInt32 client_id) {
  (void)client_id;

  if (device_object_id != OPENSOUNDCARD_DEVICE_OBJECT_ID) {
    return kAudioHardwareBadDeviceError;
  }

  if (!g_device.initialized && !OpenSoundcardDeviceInitialize()) {
    return kAudioHardwareNotReadyError;
  }

  const UInt32 previous = atomic_fetch_add_explicit(
      &g_device.running_client_count, 1, memory_order_relaxed);
  if (previous == 0) {
    atomic_store(&g_device.input_discard_before,
                 OPENSOUNDCARD_INPUT_RESET_PENDING);
    g_device.clock_seed += 1;
    osc_engine_set_running(g_device.engine, true);
    osc_engine_set_running(g_device.output_engine, true);
  }

  return kAudioHardwareNoError;
}

OSStatus OpenSoundcardDeviceStopIO(AudioObjectID device_object_id,
                                   UInt32 client_id) {
  (void)client_id;

  if (device_object_id != OPENSOUNDCARD_DEVICE_OBJECT_ID) {
    return kAudioHardwareBadDeviceError;
  }

  const UInt32 previous = atomic_load_explicit(&g_device.running_client_count,
                                               memory_order_relaxed);
  if (previous == 0) {
    return kAudioHardwareNoError;
  }

  const UInt32 prior = atomic_fetch_sub_explicit(&g_device.running_client_count,
                                                 1, memory_order_relaxed);
  if (prior == 1) {
    osc_engine_set_running(g_device.engine, false);
    osc_engine_set_running(g_device.output_engine, false);
  }

  return kAudioHardwareNoError;
}

OSStatus OpenSoundcardDeviceGetZeroTimeStamp(AudioObjectID device_object_id,
                                             Float64 *out_sample_time,
                                             UInt64 *out_host_time,
                                             UInt64 *out_seed) {
  if (device_object_id != OPENSOUNDCARD_DEVICE_OBJECT_ID) {
    return kAudioHardwareBadDeviceError;
  }

  if (out_sample_time == NULL || out_host_time == NULL || out_seed == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  if (!g_device.initialized && !OpenSoundcardDeviceInitialize()) {
    return kAudioHardwareNotReadyError;
  }

  const UInt64 now = mach_absolute_time();
  const UInt64 elapsed_ticks = now - g_device.host_time_anchor;
  const Float64 elapsed_frames =
      floor((Float64)elapsed_ticks / g_device.host_ticks_per_frame);
  const UInt64 period = OPENSOUNDCARD_ZERO_TIMESTAMP_PERIOD;
  const UInt64 period_count = (UInt64)(elapsed_frames / (Float64)period);
  const UInt64 sample_frame = period_count * period;

  *out_sample_time = (Float64)sample_frame;
  *out_host_time =
      g_device.host_time_anchor +
      (UInt64)((Float64)sample_frame * g_device.host_ticks_per_frame);
  *out_seed = g_device.clock_seed;
  return kAudioHardwareNoError;
}

OSStatus OpenSoundcardDeviceWillDoIOOperation(AudioObjectID device_object_id,
                                              UInt32 operation_id,
                                              Boolean *out_will_do,
                                              Boolean *out_will_do_in_place) {
  if (device_object_id != OPENSOUNDCARD_DEVICE_OBJECT_ID) {
    return kAudioHardwareBadDeviceError;
  }

  if (out_will_do == NULL || out_will_do_in_place == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  const Boolean handles_read =
      operation_id == kAudioServerPlugInIOOperationReadInput;
  const Boolean handles_write =
      operation_id == kAudioServerPlugInIOOperationWriteMix &&
      OpenSoundcardProtocolHasOutput(g_device.protocol_profile);
  *out_will_do = handles_read || handles_write;
  *out_will_do_in_place = handles_read || handles_write;
  return kAudioHardwareNoError;
}

OSStatus OpenSoundcardDeviceBeginIOOperation(AudioObjectID device_object_id,
                                             UInt32 operation_id) {
  (void)operation_id;

  if (device_object_id != OPENSOUNDCARD_DEVICE_OBJECT_ID) {
    return kAudioHardwareBadDeviceError;
  }

  return kAudioHardwareNoError;
}

OSStatus OpenSoundcardDeviceDoIOOperation(AudioObjectID device_object_id,
                                          AudioObjectID stream_object_id,
                                          UInt32 operation_id,
                                          UInt32 io_buffer_frame_size,
                                          void *io_main_buffer) {
  if (device_object_id != OPENSOUNDCARD_DEVICE_OBJECT_ID) {
    return kAudioHardwareBadDeviceError;
  }

  if (stream_object_id != OPENSOUNDCARD_INPUT_STREAM_OBJECT_ID &&
      stream_object_id != OPENSOUNDCARD_OUTPUT_STREAM_OBJECT_ID) {
    return kAudioHardwareBadStreamError;
  }

  if (stream_object_id == OPENSOUNDCARD_OUTPUT_STREAM_OBJECT_ID) {
    if (operation_id != kAudioServerPlugInIOOperationWriteMix ||
        !OpenSoundcardProtocolHasOutput(g_device.protocol_profile)) {
      return kAudioHardwareUnsupportedOperationError;
    }

    if (io_main_buffer == NULL) {
      return kAudioHardwareBadPropertySizeError;
    }

    osc_engine_write_interleaved(g_device.output_engine,
                                 (const Float32 *)io_main_buffer,
                                 io_buffer_frame_size);
    return kAudioHardwareNoError;
  }

  if (operation_id != kAudioServerPlugInIOOperationReadInput) {
    return kAudioHardwareUnsupportedOperationError;
  }

  if (io_main_buffer == NULL) {
    return kAudioHardwareBadPropertySizeError;
  }

  const UInt32 channel_count = OpenSoundcardActiveChannelCount();
  const size_t sample_count = (size_t)io_buffer_frame_size * channel_count;
  Float32 *output = (Float32 *)io_main_buffer;
  if (io_buffer_frame_size == 0 || !g_device.initialized ||
      g_device.engine == NULL || OpenSoundcardDeviceRunning() == 0) {
    memset(output, 0, sample_count * sizeof(Float32));
    return kAudioHardwareNoError;
  }

  /* ReadInput is the sole consumer. Discard only the previous session's
   * frames, in chunks that fit the caller's buffer. */
  uint_fast64_t cutoff = atomic_load(&g_device.input_discard_before);
  if (cutoff != 0) {
    if (cutoff == OPENSOUNDCARD_INPUT_RESET_PENDING ||
        !atomic_compare_exchange_strong(&g_device.input_discard_before,
                                        &cutoff, 0)) {
      memset(output, 0, sample_count * sizeof(Float32));
      return kAudioHardwareNoError;
    }
    OscStatusSnapshot snapshot;
    osc_engine_get_status(g_device.engine, &snapshot);
    for (UInt64 index = snapshot.read_index; index < cutoff;) {
      const UInt64 remaining = cutoff - index;
      const UInt32 chunk = remaining < io_buffer_frame_size
                               ? (UInt32)remaining
                               : io_buffer_frame_size;
      osc_engine_read_interleaved(g_device.engine, output, chunk);
      index += chunk;
    }
  }

  const uint32_t frames_read = osc_engine_read_interleaved(
      g_device.engine, output, (uint32_t)io_buffer_frame_size);
  if (frames_read < io_buffer_frame_size) {
    Float32 *silence_start = output + ((size_t)frames_read * channel_count);
    const size_t silence_count =
        ((size_t)io_buffer_frame_size - frames_read) * channel_count;
    memset(silence_start, 0, silence_count * sizeof(Float32));
  }

  return kAudioHardwareNoError;
}

OSStatus OpenSoundcardDeviceEndIOOperation(AudioObjectID device_object_id,
                                           UInt32 operation_id) {
  (void)operation_id;

  if (device_object_id != OPENSOUNDCARD_DEVICE_OBJECT_ID) {
    return kAudioHardwareBadDeviceError;
  }

  return kAudioHardwareNoError;
}
