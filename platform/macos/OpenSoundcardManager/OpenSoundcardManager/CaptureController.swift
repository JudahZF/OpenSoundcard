import Darwin
import Foundation

typealias PcapHandle = OpaquePointer
typealias Aes67ControlHandle = UnsafeMutableRawPointer

struct MonotonicPacketPacer {
  private let intervalTicks: UInt64
  private(set) var lateWakeups: UInt64 = 0
  private var deadline = mach_absolute_time()

  init(frames: Int, sampleRate: Double) {
    var timebase = mach_timebase_info_data_t()
    mach_timebase_info(&timebase)
    let nanoseconds = Double(frames) * 1_000_000_000 / sampleRate
    intervalTicks = max(1, UInt64(nanoseconds * Double(timebase.denom) / Double(timebase.numer)))
  }

  init(packetsPerSecond: Double) {
    self.init(frames: 1, sampleRate: max(packetsPerSecond, 1))
  }

  mutating func waitForNextDeadline() {
    deadline &+= intervalTicks
    let now = mach_absolute_time()
    if now < deadline {
      mach_wait_until(deadline)
    } else {
      lateWakeups &+= 1
      if now &- deadline > intervalTicks * 4 {
        deadline = now
      }
    }
  }
}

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
  var runID: UUID?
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
  var protocolProfile: ProtocolProfile = .gigaAce
  var nonBroadcastPacketCount: UInt64 = 0
  var unsupportedFrameShapeCount: UInt64 = 0
  var lastDecodeError: String?
  var observedAceFrameShape: ObservedAceFrameShape?
  var aceTransmitState: AceTransmitState = .idle
  var aes67TransmitState: Aes67TransmitState = .idle
  var txPacketCount: UInt64 = 0
  var txUnderrunCount: UInt64 = 0
  var outputBridgeAvailable = false
  var lastTxError: String?
  var tunnelStatus = "Stopped"
  var aes67SelectedStream = "Waiting"
  var aes67DiscoverySource = "None"
  var aes67PtpStatus = "None"
  var aes67SapState = "Idle"
  var aes67MdnsState = "Idle"
  var aes67RtspState = "Idle"
  var aes67RtpLossCount: UInt64 = 0
  var aes67RtpJitterSamples: Double = 0
  var aes67SequenceResetCount: UInt64 = 0
  var aes67UnsupportedStreamCount: UInt64 = 0
  var aes67LatePacketCount: UInt64 = 0
  var aes67DuplicatePacketCount: UInt64 = 0
  var aes67ReorderedPacketCount: UInt64 = 0
  var aes67ConcealedFrameCount: UInt64 = 0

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

  var txPacketsPerSecond: Double {
    guard let startedAt else {
      return 0
    }

    let elapsed = max(Date().timeIntervalSince(startedAt), 0.001)
    return Double(txPacketCount) / elapsed
  }
}

/// All streams carry equally sized channel ranges with a common RTP timestamp.
struct Aes67Layout {
  let rate: Aes67SampleRate
  let channels: UInt32
  let streams: UInt32
  let frames: UInt32
  var width: UInt32 { channels / streams }

  init?(rate: Aes67SampleRate, channels: UInt32, mtu: UInt32) {
    for count: UInt32 in [1, 2, 4] where channels.isMultiple(of: count) {
      let frames = osc_aes67_l24_samples_per_packet(rate.streamFlags, channels / count, mtu)
      if frames > 0 {
        self.rate = rate
        self.channels = channels
        self.streams = count
        self.frames = frames
        return
      }
    }
    return nil
  }
}

enum AceTransmitState: Equatable {
  case idle
  case waitingForFrameShape
  case transmitting
  case stopping
  case error(String)

  var displayName: String {
    switch self {
    case .idle:
      "Idle"
    case .waitingForFrameShape:
      "Waiting for observed ACE frame shape"
    case .transmitting:
      "Transmitting"
    case .stopping:
      "Stopping"
    case .error:
      "Error"
    }
  }
}

enum Aes67TransmitState: Equatable {
  case idle
  case announcing
  case transmitting
  case stopping
  case error(String)

  var displayName: String {
    switch self {
    case .idle:
      "Idle"
    case .announcing:
      "Announcing"
    case .transmitting:
      "Transmitting"
    case .stopping:
      "Stopping"
    case .error:
      "Error"
    }
  }
}

struct ObservedAceFrameShape: Equatable {
  static let vlanTaggedFlag: UInt32 = 1 << 0
  static let trailerFlag: UInt32 = 1 << 1

  var frameLength: UInt32
  var ethertype: UInt16
  var vlanTci: UInt16?
  var flags: UInt32
  var sequence: UInt32
  var sourceMac: [UInt8]

  var sourceMacText: String {
    CaptureController.macAddress(sourceMac)
  }

  var displayText: String {
    let vlanText = vlanTci.map { String(format: "vlan 0x%04x", $0) } ?? "untagged"
    let trailerText = flags & Self.trailerFlag != 0 ? " +2 trailer" : ""
    return
      "\(frameLength) bytes, ethertype 0x\(String(format: "%04x", ethertype)), \(vlanText)\(trailerText), src \(sourceMacText)"
  }

  func txConfig(sourceMac txSourceMac: [UInt8], sequence txSequence: UInt32)
    -> OscProtocolTxConfig
  {
    OscProtocolTxConfig(
      struct_size: UInt32(MemoryLayout<OscProtocolTxConfig>.size),
      profile: UInt32(ProtocolProfile.aceClassic.rawValue),
      channel_count: 64,
      src_mac: Self.macTuple(txSourceMac),
      dst_mac: Self.macTuple([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
      ethertype: ethertype,
      vlan_tci: vlanTci ?? 0,
      flags: flags,
      sequence: txSequence
    )
  }

  static func from(data: Data, info: OscProtocolFrameInfo) -> ObservedAceFrameShape? {
    guard data.count >= 12 else {
      return nil
    }

    let source = data.withUnsafeBytes { bytes -> [UInt8] in
      guard let base = bytes.bindMemory(to: UInt8.self).baseAddress else {
        return []
      }
      return Array(UnsafeBufferPointer(start: base + 6, count: 6))
    }

    guard source.count == 6 else {
      return nil
    }

    return ObservedAceFrameShape(
      frameLength: info.frameLen,
      ethertype: info.ethertype,
      vlanTci: info.flags & Self.vlanTaggedFlag != 0 ? info.vlanTci : nil,
      flags: info.flags,
      sequence: info.sequence,
      sourceMac: source
    )
  }

  private static func macTuple(_ mac: [UInt8]) -> (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8) {
    let padded = Array(mac.prefix(6)) + Array(repeating: UInt8(0), count: max(0, 6 - mac.count))
    return (padded[0], padded[1], padded[2], padded[3], padded[4], padded[5])
  }
}

final class CaptureController: @unchecked Sendable {

  private let queue = DispatchQueue(label: "org.opensoundcard.manager.capture")
  private let aceTransmitController = AceTransmitController()
  private let aes67TransmitController = Aes67TransmitController()
  private var current = CaptureControllerSnapshot()
  private var activeRunID: UUID?
  private var cancelledRunIDs: Set<UUID> = []

  private struct CaptureWorkerSnapshot {
    var packetCount: UInt64 = 0
    var decodedFrameCount: UInt64 = 0
    var consoleResponseCount: UInt64 = 0
    var lastConsoleMAC: String?
    var allenHeathOUIDetected = false
    var lastConsoleResponseDate: Date?
    var nonBroadcastPacketCount: UInt64 = 0
    var unsupportedFrameShapeCount: UInt64 = 0
    var lastDecodeError: String?
    var observedAceFrameShape: ObservedAceFrameShape?
    var aes67SelectedStream = "Waiting"
    var aes67DiscoverySource = "None"
    var aes67PtpStatus = "None"
    var aes67SapState = "Idle"
    var aes67MdnsState = "Idle"
    var aes67RtspState = "Idle"
    var aes67RtpLossCount: UInt64 = 0
    var aes67RtpJitterSamples: Double = 0
    var aes67SequenceResetCount: UInt64 = 0
    var aes67UnsupportedStreamCount: UInt64 = 0
    var aes67LatePacketCount: UInt64 = 0
    var aes67DuplicatePacketCount: UInt64 = 0
    var aes67ReorderedPacketCount: UInt64 = 0
    var aes67ConcealedFrameCount: UInt64 = 0

    mutating func observePacket(
      _ data: Data,
      decode: DecodeOutcome,
      frameShape: ObservedAceFrameShape?
    ) {
      packetCount += 1
      if decode.samples != nil { decodedFrameCount += 1 }
      if observedAceFrameShape == nil { observedAceFrameShape = frameShape }
      if let response = CaptureController.consoleResponse(from: data) {
        consoleResponseCount += 1
        lastConsoleMAC = response.mac
        allenHeathOUIDetected = response.allenHeathOUI
        lastConsoleResponseDate = Date()
      } else if let error = decode.error, error != .ok {
        lastDecodeError = error.displayName
        if error == .nonBroadcastDestination { nonBroadcastPacketCount += 1 }
        if error == .unsupportedFrameShape { unsupportedFrameShapeCount += 1 }
      }
    }

    mutating func observeAes67(_ result: OscProtocolResult) {
      packetCount += 1
      if result != .ok { lastDecodeError = result.displayName }
      if result == .unsupportedFrameShape { aes67UnsupportedStreamCount += 1 }
    }

    mutating func updateAes67Control(_ control: Aes67ControlHandle?) {
      guard let snapshot = CaptureController.aes67ControlSnapshot(control) else { return }
      aes67DiscoverySource = CaptureController.discoverySourceText(snapshot.discoverySource)
      aes67SapState = snapshot.sapState == 0 ? "Idle" : "Running"
      aes67MdnsState = snapshot.mdnsState == 0 ? "Idle" : "Running"
      aes67RtspState = snapshot.rtspState == 0 ? "Idle" : "Running"
      aes67PtpStatus = CaptureController.ptpStatusText(snapshot)
      aes67RtpLossCount = snapshot.rtpLossCount
      aes67RtpJitterSamples = snapshot.rtpJitterSamples
      aes67SequenceResetCount = snapshot.rtpSequenceResetCount
      if let stream = CaptureController.selectedAes67Stream(control) {
        if snapshot.selected_stream_count > 1 {
          let peer = CaptureController.ipv4AddressText(stream.source_ip)
          aes67SelectedStream =
            "\(peer) · \(snapshot.selected_stream_count) × \(stream.channelCount) ch · \(stream.sample_rate / 1000) kHz"
        } else {
          aes67SelectedStream = CaptureController.discoveredStreamText(stream)
        }
      } else {
        aes67SelectedStream = "Waiting"
      }
    }

    mutating func drainAes67(
      _ control: Aes67ControlHandle, now: UInt64,
      pcm: inout [Float32], bridge: PCMBridge
    ) {
      var stats = OscAes67PlayoutStats()
      let capacity = UInt(pcm.count)
      while true {
        let frames = osc_aes67_playout(control, now, &pcm, capacity, &stats)
        guard frames > 0 else { break }
        bridge.write(pcm, frames: UInt32(frames))
      }
      decodedFrameCount = stats.decoded_frames
      aes67LatePacketCount = stats.late_packets
      aes67DuplicatePacketCount = stats.duplicate_packets
      aes67ReorderedPacketCount = stats.reordered_packets
      aes67ConcealedFrameCount = stats.concealed_frames
    }
  }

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

  func start(
    interfaceName: String,
    profile: ProtocolProfile,
    aes67Rate: Aes67SampleRate,
    channelCount: UInt32,
    sourceIpAddress: String?,
    sourceMacAddress: String?
  ) {
    // Synchronous so the caller sees `.starting` before its next snapshot read.
    queue.sync {
      guard !self.current.isCapturing else {
        return
      }

      let channelCount =
        profile == .aceClassic ? 64 : Int(ChannelCountSetting(value: channelCount).value)
      let runID = UUID()
      self.activeRunID = runID
      self.cancelledRunIDs.remove(runID)
      self.current = CaptureControllerSnapshot(
        state: .starting,
        runID: runID,
        interfaceName: interfaceName,
        startedAt: Date(),
        channelCount: UInt32(channelCount),
        protocolProfile: profile
      )

      DispatchQueue.global(qos: .userInitiated).async {
        self.captureLoop(
          runID: runID,
          interfaceName: interfaceName,
          profile: profile,
          aes67Rate: aes67Rate,
          channelCount: channelCount,
          sourceIpAddress: sourceIpAddress,
          sourceMacAddress: sourceMacAddress
        )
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
      self.aceTransmitController.stop()
      self.aes67TransmitController.stop()
    }
  }

  private func captureLoop(
    runID: UUID,
    interfaceName: String,
    profile: ProtocolProfile,
    aes67Rate: Aes67SampleRate,
    channelCount: Int,
    sourceIpAddress: String?,
    sourceMacAddress: String?
  ) {
    do {
      let filter: String
      switch profile {
      case .tunnel:
        try runTunnel(
          runID: runID, interfaceName: interfaceName, address: sourceIpAddress,
          channelCount: channelCount)
        finishRun(runID)
        return
      case .gigaAce:
        // 0x04ee is a length field. "ether proto" would match an LLC byte.
        // Console replies to a probe are unicast to the GX4816 source MAC.
        filter = "ether[12:2] = 0x04ee and (ether broadcast or ether dst 00:04:c4:06:cf:e8)"
      case .aceClassic:
        filter = "ether broadcast"
      case .aes67:
        filter = "udp and (ip multicast or port 319 or port 320 or port 9875)"
      }
      let pcapLibrary = try PcapLibrary.shared
      let pcap = try pcapLibrary.openLive(
        interfaceName: interfaceName,
        timeoutMs: profile == .aes67 ? 1 : 10)
      defer { pcapLibrary.close(pcap) }
      try pcapLibrary.setFilter(handle: pcap, expression: filter)
      let pcmBridge = try PCMBridge(.capture, channels: channelCount)
      let sourceMac = Self.parseMacAddress(sourceMacAddress)
      let sourceIp = Self.ipv4AddressValue(sourceIpAddress) ?? 0
      let interfaceMtu =
        (try? pcapLibrary.listInterfaces())?.first { $0.name == interfaceName }?.mtu ?? 1500
      var aes67Control: Aes67ControlHandle?
      var aes67Session: Aes67Session?
      if profile == .aes67 {
        guard sourceIp != 0 else {
          throw PcapError.openFailed("AES67 requires an interface with an IPv4 address.")
        }
        guard
          let layout = Aes67Layout(
            rate: aes67Rate, channels: UInt32(channelCount), mtu: interfaceMtu)
        else {
          throw Aes67TransmitError.mtuTooSmall(Int(interfaceMtu), channelCount)
        }
        aes67Control = Self.createAes67Control(
          sourceIp: sourceIp, sourceMac: sourceMac, layout: layout)
        guard let aes67Control else { throw Aes67TransmitError.invalidControlHandle }
        aes67Session = Aes67Session(
          controlHandle: aes67Control,
          transmitter: aes67TransmitController
        )
        guard osc_aes67_control_start(aes67Control) else {
          throw Aes67TransmitError.invalidControlHandle
        }
        aes67TransmitController.start(
          interfaceName: interfaceName,
          layout: layout,
          mtu: Int(interfaceMtu),
          controlAddress: UInt(bitPattern: aes67Control)
        ) { [weak self] snapshot in
          self?.applyAes67TransmitSnapshot(snapshot, runID: runID)
        }
      } else if profile.supportsTransmit {
        aceTransmitController.start(
          interfaceName: interfaceName,
          channelCount: channelCount,
          sourceMacAddress: sourceMacAddress
        ) { [weak self] snapshot in
          self?.applyTransmitSnapshot(snapshot, runID: runID)
        }
      }
      setRunCapturing(runID)
      var worker = CaptureWorkerSnapshot()
      var playout = [Float32](
        repeating: 0, count: Int(OSC_AES67_MAX_RX_PACKET_FRAMES) * channelCount)
      var packetsUntilCancellationCheck = 256
      var lastPublish = DispatchTime.now().uptimeNanoseconds

      do {
        captureLoop: while true {
          switch try PcapLibrary.shared.nextPacket(handle: pcap) {
          case .packet(let data):
            if let aes67Control {
              let now = DispatchTime.now().uptimeNanoseconds
              let result = data.withUnsafeBytes { bytes in
                osc_aes67_ingest(
                  aes67Control, bytes.bindMemory(to: UInt8.self).baseAddress, UInt(bytes.count), now
                )
              }
              worker.observeAes67(result)
              worker.drainAes67(aes67Control, now: now, pcm: &playout, bridge: pcmBridge)
            } else {
              let decode = Self.decodedPcmFrame(
                from: data,
                profile: profile,
                channelCount: channelCount
              )
              if let decodedPCM = decode.samples {
                pcmBridge.write(decodedPCM)
              }
              if profile == .aceClassic, let info = decode.info,
                let frameShape = ObservedAceFrameShape.from(data: data, info: info)
              {
                if worker.observedAceFrameShape == nil {
                  aceTransmitController.updateFrameShape(frameShape)
                }
                worker.observePacket(data, decode: decode, frameShape: frameShape)
              } else {
                worker.observePacket(data, decode: decode, frameShape: nil)
              }
            }
            packetsUntilCancellationCheck -= 1
            if packetsUntilCancellationCheck == 0 {
              packetsUntilCancellationCheck = 256
              if stopRequested(runID) {
                break captureLoop
              }
            }
          case .timeout:
            if let aes67Control {
              worker.drainAes67(
                aes67Control, now: DispatchTime.now().uptimeNanoseconds, pcm: &playout,
                bridge: pcmBridge)
            }
            if stopRequested(runID) {
              break captureLoop
            }
          case .finished:
            break captureLoop
          }
          let now = DispatchTime.now().uptimeNanoseconds
          if now &- lastPublish >= 100_000_000 {
            worker.updateAes67Control(aes67Control)
            publishWorkerSnapshot(worker, runID: runID)
            lastPublish = now
          }
        }
        worker.updateAes67Control(aes67Control)
        publishWorkerSnapshot(worker, runID: runID)
      } catch {
        aceTransmitController.stopAndJoin()
        aes67Session?.stopAndJoin()
        failRun(runID, error: error)
        return
      }

      aceTransmitController.stopAndJoin()
      aes67Session?.stopAndJoin()
      finishRun(runID)
    } catch {
      aceTransmitController.stop()
      aes67TransmitController.stop()
      failRun(runID, error: error)
    }
  }

  private func runTunnel(
    runID: UUID, interfaceName: String, address: String?, channelCount: Int
  ) throws {
    guard let address, let ip = Self.ipv4AddressValue(address),
      let prefix = InterfaceMetadata.snapshotByName()[interfaceName]?.prefixes[address]
    else {
      throw PcapError.openFailed("Tunnel requires an interface with an IPv4 address.")
    }
    let dir = URL.applicationSupportDirectory.appending(path: "OpenSoundcard/Tunnel")
    try FileManager.default.createDirectory(
      at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
    var message = [CChar](repeating: 0, count: 512)
    let capacity = UInt(message.count)
    guard
      let session = osc_tunnel_start(
        ip, prefix, UInt16(channelCount), dir.path, &message, capacity)
    else {
      throw PcapError.openFailed(Self.tunnelMessage(message))
    }
    defer { osc_tunnel_stop(session) }
    let capture = try PCMBridge(.capture, channels: channelCount)
    let playback = try PCMBridge(.playback, channels: channelCount)
    let frames = 48
    let count = UInt(frames * channelCount)
    var input = [Float32](repeating: 0, count: Int(count))
    var output = input
    var totalFrames: UInt64 = 0
    var lastPublish: UInt64 = 0
    setRunCapturing(runID)
    while !stopRequested(runID) {
      // The network callback owns pacing. Drain several half-millisecond
      // buffers after a late wakeup, without starving cancellation.
      for _ in 0..<8 {
        guard osc_tunnel_transfer(session, &input, count, false) else { break }
        capture.write(input)
        totalFrames += UInt64(frames)
      }
      for _ in 0..<8 {
        guard playback.readFrames(into: &output) else { break }
        if !osc_tunnel_transfer(session, &output, count, true) { break }
      }
      let now = DispatchTime.now().uptimeNanoseconds
      if now &- lastPublish >= 250_000_000 {
        let packets = osc_tunnel_status(session, &message, capacity)
        let state = Self.tunnelMessage(message)
        queue.sync {
          guard activeRunID == runID else { return }
          current.tunnelStatus = state
          current.packetCount = packets
          current.decodedFrameCount = totalFrames
          current.outputBridgeAvailable = playback.isAvailable
        }
        lastPublish = now
      }
      usleep(250)
    }
  }

  private static func tunnelMessage(_ message: [CChar]) -> String {
    String(decoding: message.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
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

  private func publishWorkerSnapshot(_ snapshot: CaptureWorkerSnapshot, runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else { return }
      self.current.packetCount = snapshot.packetCount
      self.current.decodedFrameCount = snapshot.decodedFrameCount
      self.current.consoleResponseCount = snapshot.consoleResponseCount
      self.current.lastConsoleMAC = snapshot.lastConsoleMAC
      self.current.allenHeathOUIDetected = snapshot.allenHeathOUIDetected
      self.current.lastConsoleResponseDate = snapshot.lastConsoleResponseDate
      self.current.nonBroadcastPacketCount = snapshot.nonBroadcastPacketCount
      self.current.unsupportedFrameShapeCount = snapshot.unsupportedFrameShapeCount
      self.current.lastDecodeError = snapshot.lastDecodeError
      self.current.observedAceFrameShape = snapshot.observedAceFrameShape
      self.current.aes67SelectedStream = snapshot.aes67SelectedStream
      self.current.aes67DiscoverySource = snapshot.aes67DiscoverySource
      self.current.aes67PtpStatus = snapshot.aes67PtpStatus
      self.current.aes67SapState = snapshot.aes67SapState
      self.current.aes67MdnsState = snapshot.aes67MdnsState
      self.current.aes67RtspState = snapshot.aes67RtspState
      self.current.aes67RtpLossCount = snapshot.aes67RtpLossCount
      self.current.aes67RtpJitterSamples = snapshot.aes67RtpJitterSamples
      self.current.aes67SequenceResetCount = snapshot.aes67SequenceResetCount
      self.current.aes67UnsupportedStreamCount = snapshot.aes67UnsupportedStreamCount
      self.current.aes67LatePacketCount = snapshot.aes67LatePacketCount
      self.current.aes67DuplicatePacketCount = snapshot.aes67DuplicatePacketCount
      self.current.aes67ReorderedPacketCount = snapshot.aes67ReorderedPacketCount
      self.current.aes67ConcealedFrameCount = snapshot.aes67ConcealedFrameCount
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

  private func applyTransmitSnapshot(_ snapshot: AceTransmitSnapshot, runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }

      self.current.aceTransmitState = snapshot.state
      self.current.txPacketCount = snapshot.packetCount
      self.current.txUnderrunCount = snapshot.underrunCount
      self.current.outputBridgeAvailable = snapshot.outputBridgeAvailable
      self.current.lastTxError = snapshot.lastError
    }
  }

  private func applyAes67TransmitSnapshot(_ snapshot: Aes67TransmitSnapshot, runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }

      self.current.aes67TransmitState = snapshot.state
      self.current.txPacketCount = snapshot.packetCount
      self.current.txUnderrunCount = snapshot.underrunCount
      self.current.outputBridgeAvailable = snapshot.outputBridgeAvailable
      self.current.lastTxError = snapshot.lastError
    }
  }

  private struct DecodeOutcome {
    var samples: [Float32]?
    var info: OscProtocolFrameInfo?
    var error: OscProtocolResult?
  }

  private static func decodedPcmFrame(
    from data: Data,
    profile: ProtocolProfile,
    channelCount: Int
  ) -> DecodeOutcome {
    guard channelCount > 0 else {
      return DecodeOutcome(samples: nil, info: nil, error: .invalidArgument)
    }

    var samples = [Float32](repeating: 0, count: channelCount)
    var info = OscProtocolFrameInfo()
    let resultValue = data.withUnsafeBytes { bytes in
      samples.withUnsafeMutableBufferPointer { output in
        osc_protocol_decode_audio(
          UInt32(profile.rawValue),
          bytes.bindMemory(to: UInt8.self).baseAddress,
          UInt(data.count),
          UInt32(channelCount),
          output.baseAddress,
          UInt(output.count),
          &info
        )
      }
    }
    let result = resultValue
    guard result == .ok else {
      return DecodeOutcome(samples: nil, info: nil, error: result)
    }

    return DecodeOutcome(samples: samples, info: info, error: nil)
  }

  private static func createAes67Control(sourceIp: UInt32, sourceMac: [UInt8], layout: Aes67Layout)
    -> Aes67ControlHandle?
  {
    let stream = OscAes67StreamConfig(
      struct_size: UInt32(MemoryLayout<OscAes67StreamConfig>.size),
      encoding: Aes67Encoding.l24.rawValue,
      channel_count: layout.width,
      samples_per_packet: layout.frames,
      payload_type: 97,
      ssrc: defaultAes67Ssrc(sourceMac: sourceMac, sourceIp: sourceIp),
      sequence: 0,
      timestamp: 0,
      src_ip: sourceIp,
      dst_ip: 0xEF45_0002,
      src_port: 5004,
      dst_port: 5004,
      vlan_tci: 0,
      flags: layout.rate.streamFlags,
      ttl: 32,
      src_mac: macTuple(sourceMac),
      reserved: 0
    )
    var config = OscAes67ControlConfig(
      struct_size: UInt32(MemoryLayout<OscAes67ControlConfig>.size),
      interface_ip: sourceIp,
      interface_mac: stream.src_mac,
      channel_count: layout.channels,
      flags: 1 | 2 | 4,
      rtsp_port: 8554,
      tx_stream: stream
    )
    return osc_aes67_control_create(&config)
  }

  private static func selectedAes67Stream(_ controlHandle: Aes67ControlHandle?)
    -> OscAes67DiscoveredStream?
  {
    guard let controlHandle else {
      return nil
    }
    var stream = OscAes67DiscoveredStream()
    return osc_aes67_control_selected_stream(controlHandle, &stream) ? stream : nil
  }

  fileprivate static func aes67ControlSnapshot(_ controlHandle: Aes67ControlHandle?)
    -> OscAes67ControlSnapshot?
  {
    guard let controlHandle else {
      return nil
    }
    var snapshot = OscAes67ControlSnapshot()
    return osc_aes67_control_snapshot(controlHandle, &snapshot) ? snapshot : nil
  }

  private static func discoverySourceText(_ source: UInt32) -> String {
    if source & 1 != 0 {
      return "SAP/SDP"
    }
    if source & 2 != 0 {
      return "mDNS/RTSP"
    }
    if source & 4 != 0 {
      return "Observed RTP"
    }
    return "None"
  }

  private static func ptpStatusText(_ snapshot: OscAes67ControlSnapshot) -> String {
    let domain = snapshot.ptpDomain == UInt32.max ? "None" : "\(snapshot.ptpDomain)"
    let gm = withUnsafeBytes(of: snapshot.ptpGrandmasterIdentity) { bytes in
      bytes.map { String(format: "%02x", $0) }.joined(separator: "-")
    }
    let gmText = gm == "00-00-00-00-00-00-00-00" ? "None" : gm
    return
      "Domain \(domain), GM \(gmText), announce \(snapshot.ptpAnnounceCount), sync \(snapshot.ptpSyncCount)"
  }

  private static func discoveredStreamText(_ stream: OscAes67DiscoveredStream) -> String {
    let name = withUnsafeBytes(of: stream.sessionName) { raw -> String in
      let bytes = Array(raw.prefix { $0 != 0 })
      return String(bytes: bytes, encoding: .utf8) ?? "AES67 stream"
    }
    return
      "\(name) \(ipv4AddressText(stream.dstIp)):\(stream.dstPort) \(stream.channelCount)ch · \(stream.sample_rate / 1000) kHz"
  }

  private static func ipv4AddressValue(_ text: String?) -> UInt32? {
    guard let text else {
      return nil
    }
    let parts = text.split(separator: ".")
    guard parts.count == 4 else {
      return nil
    }
    var value: UInt32 = 0
    for part in parts {
      guard let byte = UInt8(part) else {
        return nil
      }
      value = (value << 8) | UInt32(byte)
    }
    return value
  }

  private static func ipv4AddressText(_ value: UInt32) -> String {
    [
      UInt8((value >> 24) & 0xff),
      UInt8((value >> 16) & 0xff),
      UInt8((value >> 8) & 0xff),
      UInt8(value & 0xff),
    ].map { "\($0)" }.joined(separator: ".")
  }

  private static func parseMacAddress(_ text: String?) -> [UInt8] {
    guard let text else {
      return [0x02, 0x4F, 0x53, 0x43, 0x00, 0x01]
    }

    let parts = text.split(separator: ":")
    guard parts.count == 6 else {
      return [0x02, 0x4F, 0x53, 0x43, 0x00, 0x01]
    }

    let bytes = parts.compactMap { UInt8($0, radix: 16) }
    return bytes.count == 6 ? bytes : [0x02, 0x4F, 0x53, 0x43, 0x00, 0x01]
  }

  private static func macTuple(_ mac: [UInt8]) -> (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8) {
    let padded = Array(mac.prefix(6)) + Array(repeating: UInt8(0), count: max(0, 6 - mac.count))
    return (padded[0], padded[1], padded[2], padded[3], padded[4], padded[5])
  }

  private static func defaultAes67Ssrc(sourceMac: [UInt8], sourceIp: UInt32) -> UInt32 {
    var hash: UInt32 = 0x811C_9DC5
    for byte in sourceMac.prefix(6) {
      hash ^= UInt32(byte)
      hash = hash &* 0x0100_0193
    }
    for shift in stride(from: 24, through: 0, by: -8) {
      hash ^= (sourceIp >> UInt32(shift)) & 0xff
      hash = hash &* 0x0100_0193
    }
    return hash
  }

  private static func consoleResponse(from data: Data) -> (mac: String, allenHeathOUI: Bool)? {
    var response = OscStageboxConsoleResponse()
    let matched = data.withUnsafeBytes { bytes in
      osc_stagebox_console_response(
        bytes.bindMemory(to: UInt8.self).baseAddress, UInt(data.count), &response)
    }
    guard matched else { return nil }
    let sourceMac = withUnsafeBytes(of: &response.src_mac) { Array($0) }
    return (macAddress(sourceMac), response.allen_heath_oui != 0)
  }

  static func macAddress(_ bytes: [UInt8]) -> String {
    bytes.map { String(format: "%02x", $0) }.joined(separator: ":")
  }
}

struct AceTransmitSnapshot {
  var state: AceTransmitState = .idle
  var packetCount: UInt64 = 0
  var underrunCount: UInt64 = 0
  var outputBridgeAvailable = false
  var lastError: String?
}

struct Aes67TransmitSnapshot {
  var state: Aes67TransmitState = .idle
  var packetCount: UInt64 = 0
  var underrunCount: UInt64 = 0
  var outputBridgeAvailable = false
  var lastError: String?
}

private final class AceTransmitController: @unchecked Sendable {
  private let queue = DispatchQueue(label: "org.opensoundcard.manager.ace-transmit")
  private let workers = DispatchGroup()
  private var current = AceTransmitSnapshot()
  private var activeRunID: UUID?
  private var cancelledRunIDs: Set<UUID> = []
  private var observedFrameShape: ObservedAceFrameShape?
  private var onSnapshot: ((AceTransmitSnapshot) -> Void)?

  func start(
    interfaceName: String,
    channelCount: Int,
    sourceMacAddress: String?,
    onSnapshot: @escaping (AceTransmitSnapshot) -> Void
  ) {
    let runID: UUID? = queue.sync {
      guard self.activeRunID == nil else {
        return nil
      }

      let runID = UUID()
      self.activeRunID = runID
      self.cancelledRunIDs.remove(runID)
      self.current = AceTransmitSnapshot(state: .waitingForFrameShape)
      self.onSnapshot = onSnapshot
      self.publishSnapshot()
      self.workers.enter()
      return runID
    }
    guard let runID else { return }
    DispatchQueue.global(qos: .userInitiated).async {
      defer { self.workers.leave() }
      self.transmitLoop(
        runID: runID,
        interfaceName: interfaceName,
        channelCount: channelCount,
        sourceMac: Self.parseMacAddress(sourceMacAddress)
      )
    }
  }

  func updateFrameShape(_ frameShape: ObservedAceFrameShape) {
    queue.async {
      if self.observedFrameShape == nil {
        self.observedFrameShape = frameShape
      }
    }
  }

  func stop() {
    queue.async {
      guard let runID = self.activeRunID else {
        return
      }

      self.cancelledRunIDs.insert(runID)
      self.current.state = .stopping
      self.publishSnapshot()
    }
  }

  func stopAndJoin() {
    stop()
    workers.wait()
  }

  private func transmitLoop(
    runID: UUID,
    interfaceName: String,
    channelCount: Int,
    sourceMac: [UInt8]
  ) {
    do {
      let pcapLibrary = try PcapLibrary.shared
      let pcap = try pcapLibrary.openLive(interfaceName: interfaceName)
      defer {
        pcapLibrary.close(pcap)
      }
      let outputBridge = try PCMBridge(.playback, channels: channelCount)
      var sequence: UInt32 = 0
      var lastPublish = DispatchTime.now().uptimeNanoseconds
      var pacer = MonotonicPacketPacer(frames: 1, sampleRate: 48_000)
      var packetsUntilCancellationCheck = 0
      var worker = AceTransmitSnapshot(state: .waitingForFrameShape)
      var pcm = [Float32](repeating: 0, count: channelCount)
      var outFrame = [UInt8](repeating: 0, count: 241)
      var frameShape: ObservedAceFrameShape?

      while true {
        if packetsUntilCancellationCheck == 0 {
          if stopRequested(runID) { break }
          packetsUntilCancellationCheck = 256
        }
        packetsUntilCancellationCheck -= 1
        if frameShape == nil { frameShape = currentFrameShape(runID) }
        guard let frameShape else {
          let now = DispatchTime.now().uptimeNanoseconds
          if now &- lastPublish >= 100_000_000 {
            publish(worker, runID: runID)
            lastPublish = now
          }
          usleep(1000)
          continue
        }

        if !outputBridge.readFrames(into: &pcm) {
          for index in pcm.indices { pcm[index] = 0 }
          worker.underrunCount += 1
        }
        worker.outputBridgeAvailable = outputBridge.isAvailable

        var config = frameShape.txConfig(sourceMac: sourceMac, sequence: sequence)
        var outLen: UInt = 0
        let result = pcm.withUnsafeMutableBufferPointer { input in
          outFrame.withUnsafeMutableBufferPointer { output in
            osc_protocol_encode_audio(
              &config,
              input.baseAddress,
              1,
              output.baseAddress,
              UInt(output.count),
              &outLen
            )
          }
        }

        guard result == .ok else {
          throw AceTransmitError.encodeFailed(
            result.displayName
          )
        }

        try outFrame.withUnsafeBytes { bytes in
          try pcapLibrary.inject(
            handle: pcap, bytes: UnsafeRawBufferPointer(rebasing: bytes.prefix(Int(outLen))))
        }
        sequence = sequence &+ 1
        worker.state = .transmitting
        worker.packetCount += 1
        let now = DispatchTime.now().uptimeNanoseconds
        if now &- lastPublish >= 100_000_000 {
          publish(worker, runID: runID)
          lastPublish = now
        }
        pacer.waitForNextDeadline()
      }

      publish(worker, runID: runID)
      finish(runID)
    } catch {
      fail(runID, error: error)
    }
  }

  private func stopRequested(_ runID: UUID) -> Bool {
    queue.sync {
      activeRunID != runID || cancelledRunIDs.contains(runID)
    }
  }

  private func currentFrameShape(_ runID: UUID) -> ObservedAceFrameShape? {
    queue.sync {
      activeRunID == runID ? observedFrameShape : nil
    }
  }

  private func publish(_ snapshot: AceTransmitSnapshot, runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else { return }
      self.current = snapshot
      self.publishSnapshot()
    }
  }

  private func publishSnapshot() {
    onSnapshot?(current)
  }

  private func finish(_ runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }

      self.cancelledRunIDs.remove(runID)
      self.activeRunID = nil
      self.current.state = .idle
      self.publishSnapshot()
      self.onSnapshot = nil
      self.observedFrameShape = nil
    }
  }

  private func fail(_ runID: UUID, error: Error) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }

      self.cancelledRunIDs.remove(runID)
      self.activeRunID = nil
      self.current.state = .error(error.localizedDescription)
      self.current.lastError = error.localizedDescription
      self.publishSnapshot()
      self.onSnapshot = nil
      self.observedFrameShape = nil
    }
  }

  private static func parseMacAddress(_ text: String?) -> [UInt8] {
    guard let text else {
      return fallbackSourceMac
    }

    let parts = text.split(separator: ":")
    guard parts.count == 6 else {
      return fallbackSourceMac
    }

    let bytes = parts.compactMap { UInt8($0, radix: 16) }
    return bytes.count == 6 ? bytes : fallbackSourceMac
  }

  private static let fallbackSourceMac: [UInt8] = [0x02, 0x4F, 0x53, 0x43, 0x00, 0x01]
}

private enum AceTransmitError: LocalizedError {
  case encodeFailed(String)

  var errorDescription: String? {
    switch self {
    case .encodeFailed(let message):
      "ACE encode failed: \(message)"
    }
  }
}

private final class Aes67Session {
  private var controlHandle: Aes67ControlHandle?
  private let transmitter: Aes67TransmitController

  init(controlHandle: Aes67ControlHandle, transmitter: Aes67TransmitController) {
    self.controlHandle = controlHandle
    self.transmitter = transmitter
  }

  func stopAndJoin() {
    guard let controlHandle else { return }
    transmitter.stopAndJoin()
    osc_aes67_control_stop(controlHandle)
    osc_aes67_control_destroy(controlHandle)
    self.controlHandle = nil
  }

  deinit {
    stopAndJoin()
  }
}

private final class Aes67TransmitController: @unchecked Sendable {
  private let queue = DispatchQueue(label: "org.opensoundcard.manager.aes67-transmit")
  private let workers = DispatchGroup()
  private var current = Aes67TransmitSnapshot()
  private var activeRunID: UUID?
  private var cancelledRunIDs: Set<UUID> = []
  private var onSnapshot: ((Aes67TransmitSnapshot) -> Void)?

  func start(
    interfaceName: String,
    layout: Aes67Layout,
    mtu: Int,
    controlAddress: UInt,
    onSnapshot: @escaping (Aes67TransmitSnapshot) -> Void
  ) {
    let runID: UUID? = queue.sync {
      guard self.activeRunID == nil else {
        return nil
      }

      let runID = UUID()
      self.activeRunID = runID
      self.cancelledRunIDs.remove(runID)
      self.current = Aes67TransmitSnapshot(state: .announcing)
      self.onSnapshot = onSnapshot
      self.publishSnapshot()
      self.workers.enter()
      return runID
    }
    guard let runID else {
      return
    }
    DispatchQueue.global(qos: .userInitiated).async {
      defer { self.workers.leave() }
      self.transmitLoop(
        runID: runID,
        interfaceName: interfaceName,
        layout: layout,
        mtu: mtu,
        controlAddress: controlAddress
      )
    }
  }

  func stop() {
    queue.async {
      guard let runID = self.activeRunID else {
        return
      }
      self.cancelledRunIDs.insert(runID)
      self.current.state = .stopping
      self.publishSnapshot()
    }
  }

  func stopAndJoin() {
    stop()
    workers.wait()
  }

  private func transmitLoop(
    runID: UUID,
    interfaceName: String,
    layout: Aes67Layout,
    mtu: Int,
    controlAddress: UInt
  ) {
    guard let controlHandle = Aes67ControlHandle(bitPattern: controlAddress) else {
      fail(runID, error: Aes67TransmitError.invalidControlHandle)
      return
    }
    var worker = Aes67TransmitSnapshot(state: .announcing)
    do {
      let pcapLibrary = try PcapLibrary.shared
      let pcap = try pcapLibrary.openLive(interfaceName: interfaceName)
      defer {
        pcapLibrary.close(pcap)
      }
      let channelCount = Int(layout.channels)
      let outputBridge = try PCMBridge(.playback, channels: channelCount)
      let samplesPerPacket = Int(layout.frames)
      var pacer = MonotonicPacketPacer(
        frames: samplesPerPacket, sampleRate: Double(layout.rate.rawValue))
      var lastPublish = DispatchTime.now().uptimeNanoseconds
      var packetsUntilCancellationCheck = 0
      var pcm = [Float32](repeating: 0, count: channelCount * samplesPerPacket)
      // The MTU limits the IP packet. Allow an Ethernet header and a VLAN tag.
      let maxFrameBytes = mtu + 18
      var outFrame = [UInt8](repeating: 0, count: maxFrameBytes * Int(layout.streams))

      while true {
        if packetsUntilCancellationCheck == 0 {
          if stopRequested(runID) { break }
          packetsUntilCancellationCheck = 256
        }
        packetsUntilCancellationCheck -= 1

        if !outputBridge.readFrames(into: &pcm) {
          for index in pcm.indices { pcm[index] = 0 }
          worker.underrunCount += 1
        }
        worker.outputBridgeAvailable = outputBridge.isAvailable

        let sampleCount = UInt(pcm.count)
        let capacity = UInt(outFrame.count)
        let length = Int(
          osc_aes67_encode_block(controlHandle, pcm, sampleCount, &outFrame, capacity))
        guard length > 0, length <= maxFrameBytes else {
          throw Aes67TransmitError.encodeFailed("Invalid stream layout or packet size")
        }
        try outFrame.withUnsafeBytes { bytes in
          for stream in 0..<Int(layout.streams) {
            let start = stream * length
            try pcapLibrary.inject(
              handle: pcap, bytes: UnsafeRawBufferPointer(rebasing: bytes[start..<(start + length)])
            )
            worker.state = .transmitting
            worker.packetCount += 1
          }
        }
        let now = DispatchTime.now().uptimeNanoseconds
        if now &- lastPublish >= 100_000_000 {
          publish(worker, runID: runID)
          lastPublish = now
        }
        pacer.waitForNextDeadline()
      }

      publish(worker, runID: runID)
      finish(runID)
    } catch {
      publish(worker, runID: runID)
      fail(runID, error: error)
    }
  }

  private func stopRequested(_ runID: UUID) -> Bool {
    queue.sync {
      activeRunID != runID || cancelledRunIDs.contains(runID)
    }
  }

  private func publish(_ snapshot: Aes67TransmitSnapshot, runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else { return }
      self.current = snapshot
      self.publishSnapshot()
    }
  }

  private func publishSnapshot() {
    onSnapshot?(current)
  }

  private func finish(_ runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }
      self.cancelledRunIDs.remove(runID)
      self.activeRunID = nil
      self.current.state = .idle
      self.publishSnapshot()
      self.onSnapshot = nil
    }
  }

  private func fail(_ runID: UUID, error: Error) {
    queue.async {
      guard self.activeRunID == runID else {
        return
      }
      self.cancelledRunIDs.remove(runID)
      self.activeRunID = nil
      self.current.state = .error(error.localizedDescription)
      self.current.lastError = error.localizedDescription
      self.publishSnapshot()
      self.onSnapshot = nil
    }
  }
}

private enum Aes67TransmitError: LocalizedError {
  case encodeFailed(String)
  case invalidControlHandle
  case mtuTooSmall(Int, Int)

  var errorDescription: String? {
    switch self {
    case .encodeFailed(let message):
      "AES67 encode failed: \(message)"
    case .invalidControlHandle:
      "AES67 control handle is invalid"
    case .mtuTooSmall(let mtu, let channels):
      "AES67 \(channels)-channel L24 packets do not fit MTU \(mtu), even at 125 µs"
    }
  }
}

/// At 128 channels a macOS FIFO can fill in 16 frames. A dedicated worker
/// drains each direction independently of packet arrival and CoreAudio blocks.
private final class PCMBridge {
  enum Direction { case capture, playback }

  private let worker: Worker
  private let thread: Thread

  init(_ direction: Direction, channels: Int) throws {
    let worker = try Worker(direction, channels: channels)
    self.worker = worker
    thread = Thread { worker.run() }
    thread.name = "OpenSoundcard PCM \(direction)"
    thread.qualityOfService = .userInteractive
    thread.start()
  }

  deinit {
    thread.cancel()
    worker.finished.wait()
  }

  var isAvailable: Bool { worker.isAvailable }

  func write(_ samples: [Float32], frames: UInt32? = nil) {
    let available = samples.count / worker.channels
    let count = min(frames ?? UInt32(available), UInt32(available))
    osc_engine_write_interleaved(worker.engine, samples, count)
  }

  func readFrames(into output: inout [Float32]) -> Bool {
    let frames = UInt32(output.count / worker.channels)
    guard worker.queued >= frames else { return false }
    return osc_engine_read_interleaved(worker.engine, &output, frames) == frames
  }

  // One producer and one consumer access each SPSC ring. Only the worker
  // thread owns the descriptor and the pending bytes.
  private final class Worker: @unchecked Sendable {
    let finished = DispatchSemaphore(value: 0)
    let channels: Int
    let engine: UnsafeMutableRawPointer
    private let direction: Direction
    private let lock = NSLock()
    private var connected = false

    var isAvailable: Bool { lock.withLock { connected } }

    var queued: UInt32 {
      var status = OscStatusSnapshot()
      osc_engine_get_status(engine, &status)
      return UInt32(status.write_index &- status.read_index)
    }

    init(_ direction: Direction, channels: Int) throws {
      self.channels = channels
      self.direction = direction
      guard let engine = osc_engine_create(UInt32(channels), 2048, 96_000) else {
        throw PcapError.openFailed("Cannot allocate the PCM bridge buffer")
      }
      self.engine = engine
    }

    deinit { osc_engine_destroy(engine) }

    func run() {
      defer { finished.signal() }
      let capture = direction == .capture
      let name = capture ? "pcm_bridge" : "output_pcm_bridge"
      let flags = (capture ? O_WRONLY : O_RDONLY) | O_NONBLOCK
      var scratch = [Float32](repeating: 0, count: channels * 256)
      while !Thread.current.isCancelled {
        let fd = OpenSoundcardIPC.openFifo(name, flags: flags)
        // Capture PCM is only useful to a reader. Drop it while none is open,
        // and drop any backlog before the first write to a new reader.
        if capture {
          scratch.withUnsafeMutableBufferPointer { buffer in
            // Eight reads of 256 frames cover the 2048-frame ring.
            for _ in 0..<8 {
              let count = min(queued, 256)
              guard count > 0 else { break }
              _ = osc_engine_read_interleaved(engine, buffer.baseAddress, count)
            }
          }
        }
        guard fd >= 0 else {
          usleep(10_000)
          continue
        }
        // A write-only open succeeds only with a reader. A read-only open
        // succeeds without a writer, so playback waits for the first read.
        var peerPresent = capture
        lock.withLock { connected = peerPresent }
        scratch.withUnsafeMutableBytes { bytes in
          guard let base = bytes.baseAddress else { return }
          let floats = base.assumingMemoryBound(to: Float32.self)
          let frameBytes = channels * MemoryLayout<Float32>.stride
          var pending = 0
          var offset = 0
          var pipe = pollfd(fd: fd, events: Int16(capture ? POLLOUT : POLLIN), revents: 0)
          while !Thread.current.isCancelled {
            if capture && pending == 0 {
              let count = min(queued, 256)
              if count == 0 {
                usleep(100)
                continue
              }
              pending = Int(osc_engine_read_interleaved(engine, floats, count)) * frameBytes
              offset = 0
            }
            let n =
              capture
              ? Darwin.write(fd, base.advanced(by: offset), pending)
              : Darwin.read(fd, base.advanced(by: pending), bytes.count - pending)
            let error = n < 0 ? errno : 0
            // Read returns 0 with no writer and EAGAIN with an idle writer.
            if !capture && error != EINTR {
              let writer = n > 0 || error == EAGAIN || error == EWOULDBLOCK
              if writer != peerPresent {
                peerPresent = writer
                lock.withLock { connected = writer }
              }
            }
            if n > 0 {
              if capture {
                offset += n
                pending -= n
              } else {
                pending += n
                let frames = pending / frameBytes
                if frames > 0 {
                  osc_engine_write_interleaved(engine, floats, UInt32(frames))
                  pending -= frames * frameBytes
                  if pending > 0 { memmove(base, base.advanced(by: frames * frameBytes), pending) }
                }
              }
            } else if n == 0 {
              // A new HAL writer always starts on a frame boundary.
              pending = 0
              usleep(500)
            } else if error == EAGAIN || error == EWOULDBLOCK {
              _ = Darwin.poll(&pipe, 1, 5)
            } else if error != EINTR {
              break
            }
          }
        }
        lock.withLock { connected = false }
        Darwin.close(fd)
      }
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
  case filterFailed(String)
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
    case .filterFailed(let message):
      "Packet filter failed: \(message)"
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

struct PcapBpfProgram {
  var bfLen: UInt32
  var bfInsns: UnsafeMutableRawPointer?
}

private struct InterfaceMetadata {
  var addresses: [String] = []
  var prefixes: [String: UInt8] = [:]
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
              if Int32(address.pointee.sa_family) == AF_INET, let mask = interface.ifa_netmask {
                metadata.prefixes[addressText] = mask.withMemoryRebound(
                  to: sockaddr_in.self, capacity: 1
                ) {
                  UInt8($0.pointee.sin_addr.s_addr.nonzeroBitCount)
                }
              }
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

  nonisolated(unsafe) private static let sharedResult = Result {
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
  private typealias Compile =
    @convention(c) (PcapHandle?, UnsafeMutableRawPointer?, UnsafePointer<CChar>?, Int32, UInt32)
    -> Int32
  private typealias SetFilter = @convention(c) (PcapHandle?, UnsafeMutableRawPointer?) -> Int32
  private typealias FreeCode = @convention(c) (UnsafeMutableRawPointer?) -> Void
  private typealias GetErr = @convention(c) (PcapHandle?) -> UnsafePointer<CChar>?

  private let library: UnsafeMutableRawPointer
  private let findAllDevs: FindAllDevs
  private let freeAllDevs: FreeAllDevs
  private let openLivePointer: OpenLive
  private let closePointer: Close
  private let nextEx: NextEx
  private let injectPointer: Inject
  private let compilePointer: Compile
  private let setFilterPointer: SetFilter
  private let freeCodePointer: FreeCode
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
    compilePointer = try Self.load("pcap_compile", from: library)
    setFilterPointer = try Self.load("pcap_setfilter", from: library)
    freeCodePointer = try Self.load("pcap_freecode", from: library)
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

  func openLive(interfaceName: String, timeoutMs: Int32 = 10) throws -> PcapHandle {
    var errbuf = [CChar](repeating: 0, count: 256)
    let handle = interfaceName.withCString { namePointer in
      errbuf.withUnsafeMutableBufferPointer { buffer in
        openLivePointer(namePointer, 65535, 1, timeoutMs, buffer.baseAddress)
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
    try frame.withUnsafeBytes { try inject(handle: handle, bytes: $0) }
  }

  func inject(handle: PcapHandle, bytes: UnsafeRawBufferPointer) throws {
    let sent = injectPointer(handle, bytes.baseAddress, bytes.count)
    guard sent == bytes.count else {
      throw PcapError.injectFailed(errorString(handle))
    }
  }

  func setFilter(handle: PcapHandle, expression: String) throws {
    var program = PcapBpfProgram(bfLen: 0, bfInsns: nil)
    let compileResult = withUnsafeMutablePointer(to: &program) { programPointer in
      expression.withCString { expressionPointer in
        compilePointer(
          handle, UnsafeMutableRawPointer(programPointer), expressionPointer, 1, UInt32.max)
      }
    }
    guard compileResult == 0 else {
      throw PcapError.filterFailed(errorString(handle))
    }
    defer {
      withUnsafeMutablePointer(to: &program) { programPointer in
        freeCodePointer(UnsafeMutableRawPointer(programPointer))
      }
    }

    let setResult = withUnsafeMutablePointer(to: &program) { programPointer in
      setFilterPointer(handle, UnsafeMutableRawPointer(programPointer))
    }
    guard setResult == 0 else {
      throw PcapError.filterFailed(errorString(handle))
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
