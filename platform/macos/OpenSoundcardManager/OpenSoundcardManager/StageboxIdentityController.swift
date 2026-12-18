import Foundation

struct StageboxProbeSnapshot {
  enum State: Equatable {
    case idle
    case starting
    case transmitting
    case stopping
    case finished
    case error(String)

    var isActive: Bool {
      self == .starting || self == .transmitting || self == .stopping
    }
  }

  var state: State = .idle
  var variant: StageboxIdentityVariant?
  var interfaceName: String?
  var startedAt: Date?
  var endsAt: Date?
  var transmittedFrames: UInt64 = 0
  var lastError: String?
}

final class StageboxIdentityController: @unchecked Sendable {
  private let queue = DispatchQueue(label: "org.opensoundcard.manager.stagebox-identity")
  private let workers = DispatchGroup()
  private var current = StageboxProbeSnapshot()
  private var activeRunID: UUID?
  private var cancelledRunIDs: Set<UUID> = []

  var snapshot: StageboxProbeSnapshot {
    queue.sync {
      current
    }
  }

  func start(interfaceName: String, variant: StageboxIdentityVariant, duration: TimeInterval) {
    let boundedDuration = min(max(duration, 1), 30)
    // Synchronous so the caller sees `.starting` before its next snapshot read.
    queue.sync {
      guard !self.current.state.isActive else {
        return
      }

      let runID = UUID()
      self.activeRunID = runID
      self.cancelledRunIDs.remove(runID)
      // `endsAt` is set when the send window opens.
      self.current = StageboxProbeSnapshot(
        state: .starting,
        variant: variant,
        interfaceName: interfaceName,
        startedAt: Date()
      )

      self.workers.enter()
      DispatchQueue.global(qos: .userInitiated).async {
        defer { self.workers.leave() }
        self.transmitLoop(
          runID: runID,
          interfaceName: interfaceName,
          variant: variant,
          duration: boundedDuration
        )
      }
    }
  }

  func stop() {
    queue.async { self.cancelActiveRun() }
  }

  /// The synchronous cancel runs after any queued start, so that start has
  /// entered `workers` before the wait.
  func stopAndJoin() {
    queue.sync { cancelActiveRun() }
    workers.wait()
  }

  private func cancelActiveRun() {
    guard let runID = activeRunID, current.state.isActive else {
      return
    }

    cancelledRunIDs.insert(runID)
    current.state = .stopping
  }

  private func transmitLoop(
    runID: UUID,
    interfaceName: String,
    variant: StageboxIdentityVariant,
    duration: TimeInterval
  ) {
    do {
      let frame = try Self.identityFrame(for: variant)
      let pcap = try PcapLibrary.shared.openLive(interfaceName: interfaceName)
      // The countdown and the send loop share this deadline.
      let deadline = DispatchTime.now().uptimeNanoseconds + UInt64(duration * 1_000_000_000)
      setRunTransmitting(runID, endsAt: Date().addingTimeInterval(duration))
      var pacer = MonotonicPacketPacer(packetsPerSecond: variant.packetRate)
      var transmittedFrames: UInt64 = 0
      var packetsUntilCancellationCheck = 0
      var lastPublish = DispatchTime.now().uptimeNanoseconds

      do {
        while DispatchTime.now().uptimeNanoseconds < deadline {
          if packetsUntilCancellationCheck == 0 {
            if stopRequested(runID) { break }
            packetsUntilCancellationCheck = 256
          }
          packetsUntilCancellationCheck -= 1
          try PcapLibrary.shared.inject(handle: pcap, frame: frame)
          transmittedFrames += 1
          let now = DispatchTime.now().uptimeNanoseconds
          if now &- lastPublish >= 100_000_000 {
            publishTransmittedFrames(transmittedFrames, runID: runID)
            lastPublish = now
          }
          pacer.waitForNextDeadline()
        }
      } catch {
        try? PcapLibrary.shared.close(pcap)
        failRun(runID, error: error)
        return
      }

      try? PcapLibrary.shared.close(pcap)
      publishTransmittedFrames(transmittedFrames, runID: runID)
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

  private func setRunTransmitting(_ runID: UUID, endsAt: Date) {
    queue.async {
      guard self.activeRunID == runID, !self.cancelledRunIDs.contains(runID) else {
        return
      }

      self.current.state = .transmitting
      self.current.endsAt = endsAt
    }
  }

  private func publishTransmittedFrames(_ count: UInt64, runID: UUID) {
    queue.async {
      guard self.activeRunID == runID else { return }
      self.current.transmittedFrames = count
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
      self.current.state = .finished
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

  private static func identityFrame(for variant: StageboxIdentityVariant) throws -> Data {
    var frame = [UInt8](repeating: 0, count: variant.frameLength)
    var frameLength: UInt = 0
    let result = frame.withUnsafeMutableBufferPointer {
      osc_stagebox_build_identity_frame(
        UInt32(variant.id), $0.baseAddress, UInt($0.count), &frameLength)
    }
    guard result == .ok else { throw StageboxProbeError.buildFailed(result.displayName) }
    return Data(frame.prefix(Int(frameLength)))
  }
}

private enum StageboxProbeError: LocalizedError {
  case buildFailed(String)

  var errorDescription: String? {
    switch self {
    case .buildFailed(let message): "Unable to build stagebox identity frame: \(message)"
    }
  }
}
