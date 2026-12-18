import Darwin
import Foundation

enum OpenSoundcardIPC {
  /// Shared with the HAL driver (`OPENSOUNDCARD_BRIDGE_DIRECTORY_PATH`).
  static let directoryPath = "/tmp/opensoundcard"
  private static let daemonUserName = "_coreaudiod"

  static func openFifo(_ name: String, flags: Int32) -> Int32 {
    guard let directory = openDirectory() else {
      return -1
    }
    defer { Darwin.close(directory) }

    let makeResult = name.withCString { mkfifoat(directory, $0, mode_t(S_IRUSR | S_IWUSR)) }
    if makeResult != 0 && errno != EEXIST {
      return -1
    }
    var status = stat()
    let valid = name.withCString {
      fstatat(directory, $0, &status, AT_SYMLINK_NOFOLLOW) == 0
    }
    guard valid, isFifo(status) else {
      return -1
    }
    let fd = name.withCString {
      openat(directory, $0, flags | O_CLOEXEC | O_NOFOLLOW)
    }
    guard fd >= 0, fstat(fd, &status) == 0, isFifo(status) else {
      if fd >= 0 { Darwin.close(fd) }
      return -1
    }
    if flags & O_ACCMODE != O_RDONLY, osc_manager_set_nosigpipe(fd) != 0 {
      Darwin.close(fd)
      return -1
    }
    return fd
  }

  static func readStatus() -> OscStatusSnapshot? {
    guard let directory = openDirectory(provision: false) else { return nil }
    defer { Darwin.close(directory) }
    let fd = openat(directory, "manager_status", O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
    guard fd >= 0 else { return nil }
    defer { Darwin.close(fd) }
    var file = stat()
    let size = MemoryLayout<OscStatusSnapshot>.stride
    // The driver atomically replaces this file every 100 ms.
    guard fstat(fd, &file) == 0, file.st_mode & S_IFMT == S_IFREG,
      file.st_uid == daemonUID, file.st_size == size,
      abs(Date().timeIntervalSince1970 - Double(file.st_mtimespec.tv_sec)) < 3
    else { return nil }
    var snapshot = OscStatusSnapshot()
    let bytes = withUnsafeMutableBytes(of: &snapshot) { Darwin.read(fd, $0.baseAddress, size) }
    guard bytes == size, snapshot.struct_size == size else { return nil }
    return snapshot
  }

  /// Atomically replaces `name` in the bridge directory. The temporary file is
  /// created in place so it inherits the directory ACL that lets the driver read it.
  static func writeFile(_ name: String, contents: Data) -> Bool {
    guard let directory = openDirectory() else {
      return false
    }
    defer { Darwin.close(directory) }

    let temporaryName = ".\(name).tmp"
    _ = unlinkat(directory, temporaryName, 0)
    let fd = openat(
      directory, temporaryName, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW,
      mode_t(S_IRUSR | S_IWUSR))
    guard fd >= 0 else {
      return false
    }
    let written = contents.withUnsafeBytes { buffer -> Bool in
      var offset = 0
      while offset < buffer.count {
        let result = Darwin.write(fd, buffer.baseAddress! + offset, buffer.count - offset)
        if result > 0 {
          offset += result
        } else if result < 0 && errno == EINTR {
          continue
        } else {
          return false
        }
      }
      return true
    }
    Darwin.close(fd)
    guard written, renameat(directory, temporaryName, directory, name) == 0 else {
      _ = unlinkat(directory, temporaryName, 0)
      return false
    }
    return true
  }

  /// FIFOs may be created by either side of the bridge.
  private static func isFifo(_ status: stat) -> Bool {
    (status.st_mode & mode_t(S_IFMT)) == mode_t(S_IFIFO)
      && (status.st_uid == getuid() || status.st_uid == daemonUID)
  }

  private static var daemonUID: uid_t? {
    getpwnam(daemonUserName)?.pointee.pw_uid
  }

  /// Opens the bridge directory, creating it 0700 if needed, and (re)applies the
  /// inheritable ACL that grants this user and `_coreaudiod` access to its files.
  private static func openDirectory(provision: Bool = true) -> Int32? {
    if provision && mkdir(directoryPath, mode_t(S_IRWXU)) != 0 && errno != EEXIST {
      return nil
    }
    let fd = Darwin.open(directoryPath, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
    guard fd >= 0 else {
      return nil
    }
    var status = stat()
    guard fstat(fd, &status) == 0, (status.st_mode & mode_t(S_IFMT)) == mode_t(S_IFDIR),
      status.st_uid == getuid(), status.st_mode & 0o077 == 0, !provision || applyACL(fd)
    else {
      Darwin.close(fd)
      return nil
    }
    return fd
  }

  private static func applyACL(_ fd: Int32) -> Bool {
    guard let daemonUID, let user = getpwuid(getuid()) else {
      return false
    }
    let permissions =
      "read,write,append,execute,delete,delete_child,readattr,writeattr,readextattr,writeextattr,readsecurity"
    let text = """
      !#acl 1
      user::\(String(cString: user.pointee.pw_name)):\(getuid()):allow,file_inherit:\(permissions)
      user::\(daemonUserName):\(daemonUID):allow,file_inherit:\(permissions)

      """
    guard let acl = acl_from_text(text) else {
      return false
    }
    defer { acl_free(UnsafeMutableRawPointer(acl)) }
    return acl_set_fd_np(fd, acl, ACL_TYPE_EXTENDED) == 0
  }
}

struct EngineStatus {
  var state: OscEngineState
  var sampleRate: Double
  var channelCount: UInt32
  var capacityFrames: UInt32
  var readIndex: UInt64
  var writeIndex: UInt64
  var packetCount: UInt64
  var decodedFrameCount: UInt64
  var underrunCount: UInt64
  var overrunCount: UInt64
  var lastErrorCode: Int32
  var protocolProfile: ProtocolProfile
  var inputChannelCount: UInt32
  var outputChannelCount: UInt32
  var txPacketCount: UInt64
  var txUnderrunCount: UInt64
}

enum OscEngineState: Int32 {
  case stopped = 0
  case starting = 1
  case running = 2
  case underrun = 3
  case error = 4

  var displayName: String {
    switch self {
    case .stopped:
      "Stopped"
    case .starting:
      "Starting"
    case .running:
      "Running"
    case .underrun:
      "Underrun"
    case .error:
      "Error"
    }
  }
}

enum ProtocolProfile: Int32, CaseIterable, Identifiable {
  case gigaAce = 0
  case aceClassic = 1
  case aes67 = 2
  case tunnel = 3

  var id: Int32 {
    rawValue
  }

  var displayName: String {
    switch self {
    case .gigaAce:
      "GigaACE"
    case .aceClassic:
      "ACE"
    case .aes67:
      "AES67"
    case .tunnel:
      "Tunnel"
    }
  }

  var diagnosticsName: String {
    switch self {
    case .gigaAce:
      "GigaACE"
    case .aceClassic:
      "ACE Classic"
    case .aes67:
      "AES67"
    case .tunnel:
      "Tunnel"
    }
  }

  var defaultSampleRate: Double {
    Double(osc_protocol_sample_rate(UInt32(rawValue)))
  }

  var inputChannelCount: UInt32 {
    64
  }

  var outputChannelCount: UInt32 {
    switch self {
    case .gigaAce:
      0
    case .aceClassic, .aes67, .tunnel:
      64
    }
  }

  var supportsTransmit: Bool {
    self != .gigaAce
  }

  var statusText: String {
    switch self {
    case .gigaAce:
      "Work in progress · RX only"
    case .aceClassic:
      "Experimental TX/RX"
    case .aes67:
      "TX/RX · Host clock"
    case .tunnel:
      "TX/RX · Tunnel v0"
    }
  }
}

extension OscProtocolResult {
  static let ok = Ok
  static let unsupportedProfile = UnsupportedProfile
  static let frameTooShort = FrameTooShort
  static let nonBroadcastDestination = NonBroadcastDestination
  static let unsupportedFrameShape = UnsupportedFrameShape
  static let outputBufferTooSmall = OutputBufferTooSmall
  static let invalidArgument = InvalidArgument

  var displayName: String {
    switch self {
    case .ok: "OK"
    case .unsupportedProfile: "Unsupported profile"
    case .frameTooShort: "Frame too short"
    case .nonBroadcastDestination: "Non-broadcast destination"
    case .unsupportedFrameShape: "Unsupported frame shape"
    case .outputBufferTooSmall: "Output buffer too small"
    case .invalidArgument: "Invalid argument"
    default: "Unknown result"
    }
  }
}

enum Aes67SampleRate: UInt32, CaseIterable {
  case khz48 = 48_000
  case khz96 = 96_000

  var streamFlags: UInt16 {
    self == .khz96 ? UInt16(OSC_AES67_STREAM_FLAG_96_KHZ) : 0
  }
}

enum Aes67Encoding: UInt32 {
  case l16 = 16
  case l24 = 24
  case l32 = 32
}

extension OscProtocolFrameInfo {
  var channelCount: UInt32 { channel_count }
  var frameLen: UInt32 { frame_len }
  var vlanTci: UInt16 { vlan_tci }
}

extension OscAes67StreamConfig {
  var channelCount: UInt32 {
    get { channel_count }
    set { channel_count = newValue }
  }
  var samplesPerPacket: UInt32 {
    get { samples_per_packet }
    set { samples_per_packet = newValue }
  }
  var payloadType: UInt32 {
    get { payload_type }
    set { payload_type = newValue }
  }
  var srcIp: UInt32 {
    get { src_ip }
    set { src_ip = newValue }
  }
  var dstIp: UInt32 {
    get { dst_ip }
    set { dst_ip = newValue }
  }
  var srcPort: UInt16 {
    get { src_port }
    set { src_port = newValue }
  }
  var dstPort: UInt16 {
    get { dst_port }
    set { dst_port = newValue }
  }
  var vlanTci: UInt16 {
    get { vlan_tci }
    set { vlan_tci = newValue }
  }
}

extension OscAes67PacketInfo {
  var channelCount: UInt32 { channel_count }
  var frameCount: UInt32 { frame_count }
}

extension OscAes67ControlSnapshot {
  var discoverySource: UInt32 { discovery_source }
  var sapState: UInt32 { sap_state }
  var mdnsState: UInt32 { mdns_state }
  var rtspState: UInt32 { rtsp_state }
  var ptpDomain: UInt32 { ptp_domain }
  var ptpGrandmasterIdentity: (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8) {
    ptp_grandmaster_identity
  }
  var ptpAnnounceCount: UInt64 { ptp_announce_count }
  var ptpSyncCount: UInt64 { ptp_sync_count }
  var rtpLossCount: UInt64 { rtp_loss_count }
  var rtpSequenceResetCount: UInt64 { rtp_sequence_reset_count }
  var rtpJitterSamples: Double { rtp_jitter_samples }
  var txMulticastIp: UInt32 { tx_multicast_ip }
  var txPort: UInt16 { tx_port }
}

extension OscAes67DiscoveredStream {
  var sessionName:
    (
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
      UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8
    )
  { session_name }
  var dstIp: UInt32 { dst_ip }
  var dstPort: UInt16 { dst_port }
  var payloadType: UInt32 { payload_type }
  var channelCount: UInt32 { channel_count }
  var samplesPerPacket: UInt32 { samples_per_packet }
}

extension OscStatusSnapshot {
  static var hasExpectedLayout: Bool {
    MemoryLayout<OscStatusSnapshot>.stride == 104
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.struct_size) == 0
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.state) == 4
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.sample_rate) == 8
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.channel_count) == 16
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.capacity_frames) == 20
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.read_index) == 24
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.write_index) == 32
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.packet_count) == 40
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.decoded_frame_count) == 48
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.underrun_count) == 56
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.overrun_count) == 64
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.last_error_code) == 72
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.protocol_profile) == 76
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.input_channel_count) == 80
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.output_channel_count) == 84
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.tx_packet_count) == 88
      && MemoryLayout<OscStatusSnapshot>.offset(of: \.tx_underrun_count) == 96
  }

  var engineStatus: EngineStatus {
    EngineStatus(
      state: OscEngineState(rawValue: Int32(state.rawValue)) ?? .error,
      sampleRate: sample_rate,
      channelCount: channel_count,
      capacityFrames: capacity_frames,
      readIndex: read_index,
      writeIndex: write_index,
      packetCount: packet_count,
      decodedFrameCount: decoded_frame_count,
      underrunCount: underrun_count,
      overrunCount: overrun_count,
      lastErrorCode: last_error_code,
      protocolProfile: ProtocolProfile(rawValue: Int32(protocol_profile.rawValue)) ?? .gigaAce,
      inputChannelCount: input_channel_count,
      outputChannelCount: output_channel_count,
      txPacketCount: tx_packet_count,
      txUnderrunCount: tx_underrun_count
    )
  }
}

enum OpenSoundcardFFISmokeTest {
  static func run() -> Bool {
    var tx = OscProtocolTxConfig()
    var stream = OscAes67StreamConfig()
    var control = OscAes67ControlConfig()
    tx.struct_size = UInt32(MemoryLayout.size(ofValue: tx))
    stream.struct_size = UInt32(MemoryLayout.size(ofValue: stream))
    control.struct_size = UInt32(MemoryLayout.size(ofValue: control))
    _ = OscProtocolFrameInfo()
    _ = OscStageboxIdentityVariant()
    _ = OscStageboxConsoleResponse()
    _ = OscAes67PacketInfo()
    _ = OscAes67ControlSnapshot()
    _ = OscAes67DiscoveredStream()
    _ = OscStatusSnapshot()
    return osc_abi_version() == OSC_ABI_VERSION
      && MemoryLayout<OscProtocolFrameInfo>.size == 28
      && MemoryLayout<OscProtocolTxConfig>.size == 36
      && MemoryLayout<OscStageboxIdentityVariant>.size == 64
      && MemoryLayout<OscStageboxConsoleResponse>.size == 12
      && MemoryLayout<OscAes67StreamConfig>.size == 56
      && MemoryLayout<OscAes67PacketInfo>.size == 64
      && MemoryLayout<OscAes67ControlConfig>.size == 84
      && MemoryLayout<OscAes67ControlSnapshot>.size == 112
      && MemoryLayout<OscAes67DiscoveredStream>.size == 128
      && OscStatusSnapshot.hasExpectedLayout
  }
}

final class OpenSoundcardHALBridge {
  func writeRuntimeConfig(settings: ManagerSettings, demoToneEnabled: Bool) {
    let value = """
      demo_tone_enabled=\(demoToneEnabled ? 1 : 0)
      protocol_profile=\(settings.protocolProfile.rawValue)
      sample_rate=\(Int(settings.sampleRate))
      channel_count=\(settings.channelCount.value)
      buffer_frames=\(settings.bufferFrames.value)
      auto_start_capture=\(settings.autoStartCapture ? 1 : 0)

      """
    // The manager must remain usable even if the HAL bridge is not writable.
    _ = OpenSoundcardIPC.writeFile("manager_control", contents: Data(value.utf8))
  }

  func status() -> EngineStatus? {
    guard osc_abi_version() == OSC_ABI_VERSION, OscStatusSnapshot.hasExpectedLayout else {
      return nil
    }
    return OpenSoundcardIPC.readStatus()?.engineStatus
  }
}
