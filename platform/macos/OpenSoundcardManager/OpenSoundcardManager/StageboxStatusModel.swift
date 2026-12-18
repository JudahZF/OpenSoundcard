import Foundation

struct StageboxStatusModel {
  enum ProbeState: Equatable {
    case disabled
    case waitingForCapture
    case probing
    case stopping
    case responding
    case noResponse
    case error(String)

    var displayName: String {
      switch self {
      case .disabled:
        "Disabled"
      case .waitingForCapture:
        "Waiting for capture"
      case .probing:
        "Probing"
      case .stopping:
        "Stopping"
      case .responding:
        "Response detected"
      case .noResponse:
        "No response"
      case .error:
        "Error"
      }
    }
  }

  var state: ProbeState = .disabled
  var activeVariant: StageboxIdentityVariant?
  var responseCount: UInt64 = 0
  var lastConsoleMAC: String?
  var allenHeathOUIDetected = false
  var lastResponseDate: Date?
  var lastError: String?
  var probeEndsAt: Date?
  var transmittedFrames: UInt64 = 0

  static let safetyWarning =
    "Isolated SLink/GigaACE test link only. Do not use probe transmit on a normal LAN."

  var responseAgeText: String {
    guard let lastResponseDate else {
      return "None"
    }

    let age = max(Date().timeIntervalSince(lastResponseDate), 0)
    if age < 1 {
      return "Just now"
    }
    return "\(Int(age))s ago"
  }

  var remainingText: String {
    guard let probeEndsAt else {
      return "None"
    }

    let remaining = max(probeEndsAt.timeIntervalSinceNow, 0)
    return "\(Int(ceil(remaining)))s"
  }
}

struct StageboxIdentityVariant: Identifiable, Hashable {
  let id: UInt8
  let name: String
  let note: String
  let ethertype: UInt16
  let streamType: UInt8
  let frameLength: Int
  let packetRate: Double

  var displayName: String {
    "\(id) \(name)"
  }

  static let all: [StageboxIdentityVariant] =
    (0..<osc_stagebox_identity_variant_count()).compactMap { index in
      var raw = OscStageboxIdentityVariant()
      guard osc_stagebox_identity_variant_at(index, &raw),
        let name = string(pointer: raw.name, count: raw.name_len),
        let note = string(pointer: raw.note, count: raw.note_len),
        let id = UInt8(exactly: raw.id),
        let ethertype = UInt16(exactly: raw.ethertype),
        let streamType = UInt8(exactly: raw.stream_type)
      else { return nil }
      return StageboxIdentityVariant(
        id: id,
        name: name,
        note: note,
        ethertype: ethertype,
        streamType: streamType,
        frameLength: Int(raw.frame_len),
        packetRate: raw.packet_rate
      )
    }

  private static func string(pointer: UnsafePointer<UInt8>?, count: UInt) -> String? {
    guard let pointer else { return nil }
    return String(decoding: UnsafeBufferPointer(start: pointer, count: Int(count)), as: UTF8.self)
  }
}
