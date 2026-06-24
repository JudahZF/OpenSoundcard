import Darwin
import Foundation

typealias PcapHandle = OpaquePointer

struct CaptureInterface: Identifiable, Hashable {
  let name: String
  let detail: String?
  let addresses: [String]
  let macAddress: String?
  let linkSpeedBitsPerSecond: UInt64?
  let mtu: UInt32?
  let isUp: Bool?
  let isRunning: Bool?

  var id: String {
    name
  }

  var displayName: String {
    if let detail, !detail.isEmpty {
      return "\(name) - \(detail)"
    }
    return name
  }

  var detailText: String {
    guard let detail, !detail.isEmpty else {
      return "None"
    }
    return detail
  }

  var ipAddressText: String {
    addresses.isEmpty ? "None" : addresses.joined(separator: ", ")
  }

  var macAddressText: String {
    macAddress ?? "Unavailable"
  }

  var linkSpeedText: String {
    guard let linkSpeedBitsPerSecond, linkSpeedBitsPerSecond > 0 else {
      return "Unavailable"
    }

    return Self.formattedBitsPerSecond(linkSpeedBitsPerSecond)
  }

  var mtuText: String {
    guard let mtu, mtu > 0 else {
      return "Unavailable"
    }
    return "\(mtu)"
  }

  var linkStatusText: String {
    guard let isUp else {
      return "Unavailable"
    }

    if !isUp {
      return "Down"
    }

    guard let isRunning else {
      return "Up"
    }
    return isRunning ? "Up, running" : "Up, not running"
  }

  var diagnosticsLines: [String] {
    [
      "Name: \(name)",
      "Description: \(detailText)",
      "IP addresses: \(ipAddressText)",
      "MAC address: \(macAddressText)",
      "Link speed: \(linkSpeedText)",
      "Link status: \(linkStatusText)",
      "MTU: \(mtuText)",
    ]
  }

  private static func formattedBitsPerSecond(_ bitsPerSecond: UInt64) -> String {
    let units: [(scale: Double, suffix: String)] = [
      (1_000_000_000_000, "Tb/s"),
      (1_000_000_000, "Gb/s"),
      (1_000_000, "Mb/s"),
      (1000, "kb/s"),
    ]
    let value = Double(bitsPerSecond)
    let unit = units.first { value >= $0.scale } ?? (1, "b/s")
    let scaled = value / unit.scale
    let format = scaled >= 10 || scaled.rounded() == scaled ? "%.0f" : "%.1f"
    return "\(String(format: format, scaled)) \(unit.suffix)"
  }
}

struct CaptureControllerSnapshot {
  enum State: Equatable {
    case stopped
    case starting
    case capturing
    case stopping
    case error(String)

    var displayName: String {
      switch self {
      case .stopped:
        "Stopped"
      case .starting:
        "Starting"
      case .capturing:
        "Capturing"
      case .stopping:
        "Stopping"
      case .error:
        "Error"
      }
    }
  }

  var state: State = .stopped
  var interfaceName: String?
  var packetCount: UInt64 = 0
  var decodedFrameCount: UInt64 = 0
  var consoleResponseCount: UInt64 = 0
  var lastConsoleMAC: String?
  var allenHeathOUIDetected = false
  var lastConsoleResponseDate: Date?
  var lastError: String?
  var startedAt: Date?
  var channelCount: UInt32 = 64

  var isCapturing: Bool {
    state == .capturing || state == .starting || state == .stopping
  }

  var packetsPerSecond: Double {
    guard let startedAt else {
      return 0
    }

    let elapsed = max(Date().timeIntervalSince(startedAt), 0.001)
    return Double(packetCount) / elapsed
  }

  var decodedFramesPerSecond: Double {
    guard let startedAt else {
      return 0
    }

    let elapsed = max(Date().timeIntervalSince(startedAt), 0.001)
    return Double(decodedFrameCount) / elapsed
  }
}

final class CaptureController {
  private static let maximumChannelCount = 64
  private static let audioBaseOffset = 24
  private static let bytesPerSample = 3
  private static let pcm24Scale: Float32 = 8_388_608

  private let queue = DispatchQueue(label: "org.opensoundcard.manager.capture")
  private var current = CaptureControllerSnapshot()
  private var activeRunID: UUID?
  private var cancelledRunIDs: Set<UUID> = []

  var snapshot: CaptureControllerSnapshot {
    queue.sync {
      current
    }
  }

  func listInterfaces() -> Result<[CaptureInterface], Error> {
    Result {
      try PcapLibrary.shared.listInterfaces()
    }
  }

  func start(interfaceName: String, channelCount: UInt32) {
    queue.async {
      guard !self.current.isCapturing else {
        return
      }

      let channelCount = Self.clampedChannelCount(channelCount)
      let runID = UUID()
      self.activeRunID = runID
      self.cancelledRunIDs.remove(runID)
      self.current = CaptureControllerSnapshot(
        state: .starting,
        interfaceName: interfaceName,
        startedAt: Date(),
        channelCount: UInt32(channelCount)
      )

      DispatchQueue.global(qos: .userInitiated).async {
        self.captureLoop(runID: runID, interfaceName: interfaceName, channelCount: channelCount)
      }
    }
  }

  func stop() {
    queue.async {
      guard let runID = self.activeRunID, self.current.isCapturing else {
        return
      }

      self.cancelledRunIDs.insert(runID)
      self.current.state = .stopping
    }
  }

  private func captureLoop(runID: UUID, interfaceName: String, channelCount: Int) {
    do {
      let pcap = try PcapLibrary.shared.openLive(interfaceName: interfaceName)
      let pcmBridge = PCMBridgeWriter()
      setRunCapturing(runID)

      do {
        captureLoop: while !stopRequested(runID) {
          switch try PcapLibrary.shared.nextPacket(handle: pcap) {
          case .packet(let data):
            let decodedPCM = Self.decodedPcmFrame(from: data, channelCount: channelCount)
            if let decodedPCM {
              pcmBridge.write(decodedPCM)
            }
            observePacket(data, decoded: decodedPCM != nil, runID: runID)
          case .timeout:
            continue
          case .finished:
            break captureLoop
          }
        }
      } catch {
        try? PcapLibrary.shared.close(pcap)
        failRun(runID, error: error)
        return
      }

      try? PcapLibrary.shared.close(pcap)
      finishRun(runID)
    } catch {
      failRun(runID, error: error)
    }
  }

  private func stopRequested(_ runID: UUID) -> Bool {
    queue.sync {
      activeRunID != runID || cancelledRunIDs.contains(runID)
    }
  }

  private func setRunCapturing(_ runID: UUID) {
    queue.async {
      guard self.activeRunID == runID, !self.cancelledRunIDs.contains(runID) else {
        return
      }

      self.current.state = .capturing
      self.current.lastError = nil
    }
  }

  private func finishRun(_ runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }

      self.cancelledRunIDs.remove(runID)
      self.activeRunID = nil
      if case .error = self.current.state {
        return
      }
      self.current.state = .stopped
    }
  }

  private func failRun(_ runID: UUID, error: Error) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }

      self.cancelledRunIDs.remove(runID)
      self.activeRunID = nil
      self.current.state = .error(error.localizedDescription)
      self.current.lastError = error.localizedDescription
    }
  }

  private func observePacket(_ data: Data, decoded: Bool, runID: UUID) {
    let response = Self.consoleResponse(from: data)
    queue.async {
      guard self.activeRunID == runID else {
        return
      }

      self.current.packetCount += 1
      if decoded {
        self.current.decodedFrameCount += 1
      }
      if let response {
        self.current.consoleResponseCount += 1
        self.current.lastConsoleMAC = response.mac
        self.current.allenHeathOUIDetected = response.allenHeathOUI
        self.current.lastConsoleResponseDate = Date()
      }
    }
  }

  private static func clampedChannelCount(_ channelCount: UInt32) -> Int {
    let allowed = [2, 8, 16, 32, 64]
    if allowed.contains(Int(channelCount)) {
      return Int(channelCount)
    }
    return maximumChannelCount
  }

  private static func decodedPcmFrame(from data: Data, channelCount: Int) -> [Float32]? {
    guard data.count >= audioBaseOffset + bytesPerSample else {
      return nil
    }

    return data.withUnsafeBytes { bytes in
      guard let base = bytes.bindMemory(to: UInt8.self).baseAddress else {
        return nil
      }

      let isBroadcast = (0..<6).allSatisfy { base[$0] == 0xFF }
      let ethertype = UInt16(base[12]) << 8 | UInt16(base[13])
      guard isBroadcast, ethertype == 0x04EE else {
        return nil
      }

      let availableAudio = data.count - audioBaseOffset
      let decodedChannels = min(availableAudio / bytesPerSample, channelCount)
      guard decodedChannels > 0 else {
        return nil
      }

      var samples = [Float32](repeating: 0, count: channelCount)
      for channel in 0..<decodedChannels {
        let offset = audioBaseOffset + channel * bytesPerSample
        let raw =
          UInt32(base[offset]) << 16 | UInt32(base[offset + 1]) << 8
          | UInt32(base[offset + 2])
        samples[channel] = Float32(signExtendPcm24(raw)) / pcm24Scale
      }

      return samples
    }
  }

  private static func signExtendPcm24(_ sample24: UInt32) -> Int32 {
    let masked = sample24 & 0x00FF_FFFF
    if masked & 0x0080_0000 != 0 {
      return Int32(bitPattern: masked | 0xFF00_0000)
    }

    return Int32(masked)
  }

  private static func consoleResponse(from data: Data) -> (mac: String, allenHeathOUI: Bool)? {
    guard data.count >= 24 else {
      return nil
    }

    return data.withUnsafeBytes { bytes in
      guard let base = bytes.bindMemory(to: UInt8.self).baseAddress else {
        return nil
      }

      let ethertype = UInt16(base[12]) << 8 | UInt16(base[13])
      guard ethertype == 0x04EE else {
        return nil
      }

      let gx4816: [UInt8] = [0x00, 0x04, 0xC4, 0x06, 0xCF, 0xE8]
      let src = Array(UnsafeBufferPointer(start: base + 6, count: 6))
      guard src != gx4816 else {
        return nil
      }

      let knownAvantis = src == [0x00, 0x04, 0xC4, 0x08, 0xC8, 0x54]
      let allenHeathOUI = src.prefix(3).elementsEqual([0x00, 0x04, 0xC4])
      let consoleHeader =
        Array(UnsafeBufferPointer(start: base + 14, count: 5))
        == [0x00, 0x00, 0x04, 0xEA, 0x00]
      guard knownAvantis || (allenHeathOUI && consoleHeader) else {
        return nil
      }

      return (macAddress(src), allenHeathOUI)
    }
  }

  static func macAddress(_ bytes: [UInt8]) -> String {
    bytes.map { String(format: "%02x", $0) }.joined(separator: ":")
  }
}

private final class PCMBridgeWriter {
  private static let path = "/tmp/opensoundcard_pcm_bridge"
  private static let retryInterval: TimeInterval = 0.5

  private var fd: Int32 = -1
  private var lastOpenAttempt = Date.distantPast

  deinit {
    closeIfOpen()
  }

  func write(_ samples: [Float32]) {
    guard openIfNeeded() else {
      return
    }

    samples.withUnsafeBytes { buffer in
      guard var cursor = buffer.baseAddress else {
        return
      }

      var remaining = buffer.count
      while remaining > 0 {
        let written = Darwin.write(fd, cursor, remaining)
        if written > 0 {
          remaining -= written
          cursor = cursor.advanced(by: written)
          continue
        }

        let error = errno
        if error == EINTR {
          continue
        }

        if error == EPIPE || error == ENXIO || error == EBADF {
          closeIfOpen()
        }
        break
      }
    }
  }

  private func openIfNeeded() -> Bool {
    if fd >= 0 {
      return true
    }

    let now = Date()
    guard now.timeIntervalSince(lastOpenAttempt) >= Self.retryInterval else {
      return false
    }
    lastOpenAttempt = now

    let makeFifoResult = Self.path.withCString { path in
      mkfifo(path, mode_t(S_IRUSR | S_IWUSR))
    }
    guard makeFifoResult == 0 || errno == EEXIST else {
      return false
    }

    var fileStatus = stat()
    guard lstat(Self.path, &fileStatus) == 0,
      (fileStatus.st_mode & mode_t(S_IFMT)) == mode_t(S_IFIFO)
    else {
      return false
    }

    fd = Darwin.open(Self.path, O_WRONLY | O_NONBLOCK)
    if fd < 0 {
      fd = -1
      return false
    }

    return true
  }

  private func closeIfOpen() {
    if fd >= 0 {
      Darwin.close(fd)
      fd = -1
    }
  }
}

enum PcapPacketReadResult {
  case packet(Data)
  case timeout
  case finished
}

enum PcapError: LocalizedError {
  case libraryUnavailable
  case symbolMissing(String)
  case listFailed(String)
  case openFailed(String)
  case readFailed(String)
  case injectFailed(String)

  var errorDescription: String? {
    switch self {
    case .libraryUnavailable:
      "libpcap is unavailable on this host"
    case .symbolMissing(let symbol):
      "libpcap symbol missing: \(symbol)"
    case .listFailed(let message):
      "Interface list failed: \(message)"
    case .openFailed(let message):
      "Interface open failed: \(message)"
    case .readFailed(let message):
      "Packet read failed: \(message)"
    case .injectFailed(let message):
      "Packet inject failed: \(message)"
    }
  }
}

struct PcapInterfaceRecord {
  var next: UnsafeMutablePointer<PcapInterfaceRecord>?
  var name: UnsafeMutablePointer<CChar>?
  var description: UnsafeMutablePointer<CChar>?
  var addresses: UnsafeMutableRawPointer?
  var flags: UInt32
}

struct PcapPacketHeader {
  var ts: timeval
  var caplen: UInt32
  var len: UInt32
}

private struct InterfaceMetadata {
  var addresses: [String] = []
  var macAddress: String?
  var linkSpeedBitsPerSecond: UInt64?
  var mtu: UInt32?
  var isUp: Bool?
  var isRunning: Bool?

  static func snapshotByName() -> [String: InterfaceMetadata] {
    var interfaces: UnsafeMutablePointer<ifaddrs>?
    guard getifaddrs(&interfaces) == 0 else {
      return [:]
    }
    defer {
      freeifaddrs(interfaces)
    }

    var metadataByName: [String: InterfaceMetadata] = [:]
    var cursor = interfaces
    while let pointer = cursor {
      let interface = pointer.pointee
      if let namePointer = interface.ifa_name {
        let name = String(cString: namePointer)
        var metadata = metadataByName[name, default: InterfaceMetadata()]
        metadata.isUp = hasFlag(interface.ifa_flags, IFF_UP)
        metadata.isRunning = hasFlag(interface.ifa_flags, IFF_RUNNING)

        if let address = interface.ifa_addr {
          switch Int32(address.pointee.sa_family) {
          case AF_INET, AF_INET6:
            if let addressText = numericAddress(from: address),
              !metadata.addresses.contains(addressText)
            {
              metadata.addresses.append(addressText)
            }
          case AF_LINK:
            metadata.macAddress = macAddress(from: address) ?? metadata.macAddress
            applyLinkData(from: interface, to: &metadata)
          default:
            break
          }
        }

        metadataByName[name] = metadata
      }
      cursor = pointer.pointee.ifa_next
    }

    return metadataByName
  }

  private static func hasFlag(_ flags: UInt32, _ flag: Int32) -> Bool {
    flags & UInt32(flag) != 0
  }

  private static func numericAddress(from address: UnsafeMutablePointer<sockaddr>) -> String? {
    var host = [CChar](repeating: 0, count: Int(NI_MAXHOST))
    let result = getnameinfo(
      address,
      socklen_t(address.pointee.sa_len),
      &host,
      socklen_t(host.count),
      nil,
      0,
      NI_NUMERICHOST
    )

    guard result == 0 else {
      return nil
    }
    return String(cString: host)
  }

  private static func macAddress(from address: UnsafeMutablePointer<sockaddr>) -> String? {
    let linkAddress = address.withMemoryRebound(to: sockaddr_dl.self, capacity: 1) { pointer in
      pointer.pointee
    }
    let nameLength = Int(linkAddress.sdl_nlen)
    let addressLength = Int(linkAddress.sdl_alen)
    guard addressLength == 6 else {
      return nil
    }

    return withUnsafeBytes(of: linkAddress.sdl_data) { bytes -> String? in
      let addressStart = nameLength
      let addressEnd = addressStart + addressLength
      guard addressEnd <= bytes.count else {
        return nil
      }

      return bytes[addressStart..<addressEnd]
        .map { String(format: "%02x", $0) }
        .joined(separator: ":")
    }
  }

  private static func applyLinkData(from interface: ifaddrs, to metadata: inout InterfaceMetadata) {
    guard let rawData = interface.ifa_data else {
      return
    }

    let linkData = rawData.assumingMemoryBound(to: if_data.self).pointee
    if linkData.ifi_baudrate > 0 {
      metadata.linkSpeedBitsPerSecond = UInt64(linkData.ifi_baudrate)
    }
    if linkData.ifi_mtu > 0 {
      metadata.mtu = UInt32(linkData.ifi_mtu)
    }
  }
}

final class PcapLibrary {
  static var shared: PcapLibrary {
    get throws {
      try sharedResult.get()
    }
  }

  private static let sharedResult = Result {
    try PcapLibrary()
  }

  private typealias FindAllDevs =
    @convention(c) (
      UnsafeMutablePointer<UnsafeMutableRawPointer?>?,
      UnsafeMutablePointer<CChar>?
    ) -> Int32
  private typealias FreeAllDevs = @convention(c) (UnsafeMutableRawPointer?) -> Void
  private typealias OpenLive =
    @convention(c) (UnsafePointer<CChar>?, Int32, Int32, Int32, UnsafeMutablePointer<CChar>?)
    -> PcapHandle?
  private typealias Close = @convention(c) (PcapHandle?) -> Void
  private typealias NextEx =
    @convention(c) (
      PcapHandle?,
      UnsafeMutablePointer<UnsafeRawPointer?>?,
      UnsafeMutablePointer<UnsafePointer<UInt8>?>?
    ) -> Int32
  private typealias Inject = @convention(c) (PcapHandle?, UnsafeRawPointer?, Int) -> Int
  private typealias GetErr = @convention(c) (PcapHandle?) -> UnsafePointer<CChar>?

  private let library: UnsafeMutableRawPointer
  private let findAllDevs: FindAllDevs
  private let freeAllDevs: FreeAllDevs
  private let openLivePointer: OpenLive
  private let closePointer: Close
  private let nextEx: NextEx
  private let injectPointer: Inject
  private let getErr: GetErr

  private init() throws {
    guard let library = Self.openLibrary() else {
      throw PcapError.libraryUnavailable
    }

    self.library = library
    findAllDevs = try Self.load("pcap_findalldevs", from: library)
    freeAllDevs = try Self.load("pcap_freealldevs", from: library)
    openLivePointer = try Self.load("pcap_open_live", from: library)
    closePointer = try Self.load("pcap_close", from: library)
    nextEx = try Self.load("pcap_next_ex", from: library)
    injectPointer = try Self.load("pcap_inject", from: library)
    getErr = try Self.load("pcap_geterr", from: library)
  }

  deinit {
    dlclose(library)
  }

  func listInterfaces() throws -> [CaptureInterface] {
    var devices: UnsafeMutableRawPointer?
    var errbuf = [CChar](repeating: 0, count: 256)
    let result = errbuf.withUnsafeMutableBufferPointer { buffer in
      findAllDevs(&devices, buffer.baseAddress)
    }

    guard result == 0 else {
      throw PcapError.listFailed(Self.errbufString(errbuf))
    }

    defer {
      freeAllDevs(devices)
    }

    let metadataByName = InterfaceMetadata.snapshotByName()
    var interfaces: [CaptureInterface] = []
    var cursor = devices
    while let record = cursor {
      let interface = record.assumingMemoryBound(to: PcapInterfaceRecord.self).pointee
      if let namePointer = interface.name {
        let name = String(cString: namePointer)
        let detail = interface.description.map { String(cString: $0) }
        let metadata = metadataByName[name] ?? InterfaceMetadata()
        interfaces.append(
          CaptureInterface(
            name: name,
            detail: detail,
            addresses: metadata.addresses,
            macAddress: metadata.macAddress,
            linkSpeedBitsPerSecond: metadata.linkSpeedBitsPerSecond,
            mtu: metadata.mtu,
            isUp: metadata.isUp,
            isRunning: metadata.isRunning
          )
        )
      }
      cursor = UnsafeMutableRawPointer(interface.next)
    }

    return interfaces
  }

  func openLive(interfaceName: String) throws -> PcapHandle {
    var errbuf = [CChar](repeating: 0, count: 256)
    let handle = interfaceName.withCString { namePointer in
      errbuf.withUnsafeMutableBufferPointer { buffer in
        openLivePointer(namePointer, 65535, 1, 250, buffer.baseAddress)
      }
    }

    guard let handle else {
      throw PcapError.openFailed(Self.errbufString(errbuf))
    }

    return handle
  }

  func close(_ handle: PcapHandle) {
    closePointer(handle)
  }

  func nextPacket(handle: PcapHandle) throws -> PcapPacketReadResult {
    var header: UnsafeRawPointer?
    var data: UnsafePointer<UInt8>?
    let result = nextEx(handle, &header, &data)

    switch result {
    case 1:
      guard let header, let data else {
        return .timeout
      }
      let packetHeader = header.assumingMemoryBound(to: PcapPacketHeader.self).pointee
      return .packet(Data(bytes: data, count: Int(packetHeader.caplen)))
    case 0:
      return .timeout
    case -2:
      return .finished
    default:
      throw PcapError.readFailed(errorString(handle))
    }
  }

  func inject(handle: PcapHandle, frame: Data) throws {
    let sent = frame.withUnsafeBytes { bytes in
      injectPointer(handle, bytes.baseAddress, frame.count)
    }

    guard sent == frame.count else {
      throw PcapError.injectFailed(errorString(handle))
    }
  }

  private func errorString(_ handle: PcapHandle) -> String {
    guard let pointer = getErr(handle) else {
      return "unknown pcap error"
    }
    return String(cString: pointer)
  }

  private static func openLibrary() -> UnsafeMutableRawPointer? {
    for path in ["/usr/lib/libpcap.A.dylib", "/usr/lib/libpcap.dylib", "libpcap.dylib"] {
      if let library = dlopen(path, RTLD_NOW) {
        return library
      }
    }
    return nil
  }

  private static func load<T>(_ symbol: String, from library: UnsafeMutableRawPointer) throws -> T {
    guard let pointer = dlsym(library, symbol) else {
      throw PcapError.symbolMissing(symbol)
    }

    return unsafeBitCast(pointer, to: T.self)
  }

  private static func errbufString(_ errbuf: [CChar]) -> String {
    errbuf.withUnsafeBufferPointer { buffer in
      guard let base = buffer.baseAddress, base.pointee != 0 else {
        return "unknown pcap error"
      }
      return String(cString: base)
    }
  }
}
