import AppKit
import Foundation
import UniformTypeIdentifiers

@MainActor
final class StatusModel: ObservableObject {
  @Published private(set) var pluginInstalled = false
  @Published private(set) var deviceLoaded = false
  @Published private(set) var bridgeConnected = false
  @Published private(set) var installState = DeviceInstallState.empty
  @Published private(set) var captureInterfaces: [CaptureInterface] = []
  @Published private(set) var selectedInterfaceID = ""
  @Published private(set) var selectedInterface = "No interface selected"
  @Published private(set) var stageboxIdentification = "Disabled"
  @Published private(set) var activeVariant = "None"
  @Published private(set) var consoleResponseFrames: UInt64 = 0
  @Published private(set) var lastConsoleMAC = "None"
  @Published private(set) var allenHeathOUIDetected = false
  @Published private(set) var lastResponseAge = "None"
  @Published private(set) var lastProbeError = "None"
  @Published private(set) var safetyWarning = "None"
  @Published private(set) var status = EngineStatus.empty
  @Published private(set) var packetsPerSecond: Double = 0
  @Published private(set) var decodedFramesPerSecond: Double = 0
  @Published private(set) var demoToneEnabled = false
  @Published private(set) var diagnosticsExportStatus = "Not exported"
  @Published private(set) var selectedProtocolProfile = ProtocolProfile.gigaAce
  @Published private(set) var selectedAes67Rate = Aes67SampleRate.khz48
  @Published private var preferredChannelCount: UInt32 = 64
  @Published private(set) var selectedBufferFrames: UInt32 = 256
  @Published private(set) var autoStartCapture = false
  @Published private(set) var halSettingsWriteFailed = false
  @Published var abletonValidationNotes = ""
  @Published var selectedStageboxVariantID: UInt8 = 1
  @Published var probeDurationSeconds: Double = 10

  private let halBridge = OpenSoundcardHALBridge()
  private let deviceInstallController = DeviceInstallController()
  private let captureController = CaptureController()
  private let stageboxController = StageboxIdentityController()
  private var captureSnapshot = CaptureControllerSnapshot()
  private var stageboxStatus = StageboxStatusModel()
  /// A probe waits here until capture runs on its interface.
  @Published private var pendingProbe: ProbeRequest?
  private var probeRequestError: String?
  /// Capture run and response count when the current probe started.
  private var probeBaseline: (runID: UUID?, count: UInt64)?
  private var probeSawResponse = false
  nonisolated(unsafe) private var pollTimer: Timer?

  private struct ProbeRequest {
    let interfaceName: String
    let variant: StageboxIdentityVariant
    let duration: TimeInterval
  }

  init() {
    let settings = ManagerSettings.load()
    selectedInterfaceID = settings.selectedInterfaceID
    selectedInterface =
      settings.selectedInterfaceID.isEmpty
      ? "No interface selected"
      : settings.selectedInterfaceID
    selectedProtocolProfile = settings.protocolProfile
    selectedAes67Rate = settings.aes67Rate
    preferredChannelCount = settings.channelCount.value
    selectedBufferFrames = settings.bufferFrames.value
    autoStartCapture = settings.autoStartCapture

    refreshInstallState()
    refreshCaptureInterfaces()
    poll()

    let savedInterfaceID = settings.selectedInterfaceID
    if settings.autoStartCapture, !savedInterfaceID.isEmpty, selectedInterfaceID == savedInterfaceID
    {
      startCapture()
    }

    pollTimer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
      Task { @MainActor in
        self?.poll()
      }
    }
  }

  deinit {
    pollTimer?.invalidate()
    stageboxController.stopAndJoin()
  }

  var ffiAvailability: String {
    bridgeConnected ? "HAL bridge connected" : "HAL bridge unavailable"
  }

  var ffiTone: StatusTone {
    bridgeConnected ? .good : .warning
  }

  var pluginStatus: String {
    installState.pluginStatusText
  }

  var deviceStatus: String {
    installState.deviceStatusText
  }

  var pluginPathText: String {
    installState.installedPathText
  }

  var pluginVersionText: String {
    installState.installedVersionText
  }

  var pluginVersionMatchText: String {
    installState.versionMatchText
  }

  var installRestartSuggestion: String? {
    installState.restartRecommendation
  }

  var installScriptPaths: [InstallScriptPath] {
    installState.scriptPaths
  }

  var sampleRateText: String {
    let sampleRate = activeSampleRate
    return "\(Int(sampleRate / 1000)) kHz"
  }

  var selectedProtocolText: String {
    selectedProtocolProfile.displayName
  }

  var activeProtocolText: String {
    activeProtocolProfile.displayName
  }

  var profileStatusText: String {
    selectedProtocolProfile.statusText
  }

  var selectedSampleRateText: String {
    "\(Int(currentSettings.sampleRate / 1000)) kHz"
  }

  var inputChannelsText: String {
    "\(activeInputChannelCount)"
  }

  var outputChannelsText: String {
    "\(activeOutputChannelCount)"
  }

  var selectedInputChannelsText: String {
    if selectedProtocolProfile != .aceClassic {
      return "\(selectedChannelCount)"
    }
    return "\(selectedProtocolProfile.inputChannelCount)"
  }

  var selectedOutputChannelsText: String {
    if selectedProtocolProfile == .aes67 || selectedProtocolProfile == .tunnel {
      return "\(selectedChannelCount)"
    }
    return "\(selectedProtocolProfile.outputChannelCount)"
  }

  var channelsText: String {
    "\(activeChannelCount)"
  }

  var selectedChannelCountText: String {
    "\(selectedChannelCount)"
  }

  var selectedBufferFramesText: String {
    "\(selectedBufferFrames) samples"
  }

  var activeBufferFramesText: String {
    "\(activeBufferFrames) samples"
  }

  var selectedLatencyText: String {
    BufferFrameSetting(value: selectedBufferFrames).latencyText(
      sampleRate: currentSettings.sampleRate)
  }

  var activeLatencyText: String {
    BufferFrameSetting(value: activeBufferFrames).latencyText(sampleRate: activeSampleRate)
  }

  var encodingText: String {
    "32-bit float CoreAudio"
  }

  var settingsApplyStateText: String {
    if halSettingsWriteFailed {
      return "Write failed"
    }
    guard bridgeConnected else {
      return "Pending HAL connection"
    }
    return hasPendingHALSettings ? "Restart CoreAudio to apply" : "Applied"
  }

  var hasPendingHALSettings: Bool {
    guard bridgeConnected else {
      return false
    }
    return activeProtocolProfile != selectedProtocolProfile
      || activeChannelCount != selectedChannelCount
      || activeBufferFrames != selectedBufferFrames
      || Int(activeSampleRate.rounded()) != Int(currentSettings.sampleRate)
  }

  var protocolProfiles: [ProtocolProfile] {
    ProtocolProfile.allCases
  }

  var channelCountSettings: [ChannelCountSetting] {
    if selectedProtocolProfile == .aceClassic { return [ChannelCountSetting(value: 64)] }
    guard selectedProtocolProfile == .aes67 else { return ChannelCountSetting.all }
    return ChannelCountSetting.all.filter {
      Aes67Layout(
        rate: selectedAes67Rate, channels: $0.value, mtu: selectedCaptureInterface?.mtu ?? 1500)
        != nil
    }
  }

  var aes67LayoutText: String {
    guard
      let layout = Aes67Layout(
        rate: selectedAes67Rate, channels: selectedChannelCount,
        mtu: selectedCaptureInterface?.mtu ?? 1500)
    else { return "MTU too small" }
    return
      "\(layout.streams) × \(layout.width) ch · \(layout.frames * 1000 == layout.rate.rawValue ? "1 ms" : "125 µs")"
  }

  var selectedChannelCount: UInt32 {
    if selectedProtocolProfile == .aceClassic { return selectedProtocolProfile.inputChannelCount }
    return min(preferredChannelCount, channelCountSettings.last?.value ?? preferredChannelCount)
  }

  var bufferFrameSettings: [BufferFrameSetting] {
    BufferFrameSetting.all
  }

  var isChannelCountSelectionDisabled: Bool {
    selectedProtocolProfile == .aceClassic || isRunning
  }

  var captureState: String {
    switch captureSnapshot.state {
    case .error(let message):
      return message.isEmpty ? "Error" : "Error"
    default:
      return captureSnapshot.state.displayName
    }
  }

  var captureTone: StatusTone {
    switch captureSnapshot.state {
    case .capturing:
      .good
    case .starting, .stopping:
      .warning
    case .error:
      .error
    case .stopped:
      bridgeConnected ? .neutral : .warning
    }
  }

  var isRunning: Bool {
    captureSnapshot.isCapturing
  }

  var captureButtonTitle: String {
    isRunning ? "Stop Capture" : "Start Capture"
  }

  var demoToneButtonTitle: String {
    demoToneEnabled ? "Stop Demo Tone" : "Demo Tone"
  }

  var selectedStageboxVariant: StageboxIdentityVariant {
    StageboxIdentityVariant.all.first { $0.id == selectedStageboxVariantID }
      ?? StageboxIdentityVariant.all[0]
  }

  var stageboxProbeButtonTitle: String {
    switch stageboxController.snapshot.state {
    case .stopping:
      "Stopping Stagebox Probe"
    case .starting, .transmitting:
      "Stop Stagebox Probe"
    case .idle, .finished, .error:
      pendingProbe != nil ? "Stop Stagebox Probe" : "Start Stagebox Probe"
    }
  }

  var stageboxProbeSystemImage: String {
    isProbeActive ? "stop.fill" : "dot.radiowaves.left.and.right"
  }

  var isInterfaceSelectionDisabled: Bool {
    isRunning || isProbeActive
  }

  var isStageboxProbeDisabled: Bool {
    selectedProtocolProfile != .gigaAce
  }

  /// Pending HAL settings block new probes. Stop stays available.
  var isStageboxProbeButtonDisabled: Bool {
    isStageboxProbeDisabled || (hasPendingHALSettings && !isProbeActive)
  }

  private var isProbeActive: Bool {
    pendingProbe != nil || stageboxController.snapshot.state.isActive
  }

  var selectedInterfaceDisplayName: String {
    selectedCaptureInterface?.displayName ?? selectedInterface
  }

  var selectedInterfaceDescriptionText: String {
    selectedCaptureInterface?.detailText ?? "Unavailable"
  }

  var selectedInterfaceIPText: String {
    selectedCaptureInterface?.ipAddressText ?? "Unavailable"
  }

  var selectedInterfaceMACText: String {
    selectedCaptureInterface?.macAddressText ?? "Unavailable"
  }

  var selectedInterfaceSpeedText: String {
    selectedCaptureInterface?.linkSpeedText ?? "Unavailable"
  }

  var selectedInterfaceStatusText: String {
    selectedCaptureInterface?.linkStatusText ?? "Unavailable"
  }

  var selectedInterfaceMTUText: String {
    selectedCaptureInterface?.mtuText ?? "Unavailable"
  }

  var packetsPerSecondText: String {
    packetsPerSecond.formatted(.number.precision(.fractionLength(0)))
  }

  var decodedFramesPerSecondText: String {
    decodedFramesPerSecond.formatted(.number.precision(.fractionLength(0)))
  }

  var consoleResponseFramesText: String {
    "\(consoleResponseFrames)"
  }

  var allenHeathOUIDetectedText: String {
    allenHeathOUIDetected ? "Yes" : "No"
  }

  var lastResponseAgeText: String {
    lastResponseAge
  }

  var probeRemainingText: String {
    stageboxStatus.remainingText
  }

  var transmittedFramesText: String {
    "\(stageboxStatus.transmittedFrames)"
  }

  var fillEstimateText: String {
    guard status.capacityFrames > 0 else {
      return "0%"
    }

    let fillFrames =
      status.writeIndex >= status.readIndex ? status.writeIndex - status.readIndex : 0
    // The HAL ring reserves four periods of the selected buffer size.
    let fill = min(Double(fillFrames) / (4 * Double(status.capacityFrames)), 1.0)
    return fill.formatted(.percent.precision(.fractionLength(0)))
  }

  var readIndexText: String {
    "\(status.readIndex)"
  }

  var writeIndexText: String {
    "\(status.writeIndex)"
  }

  var underrunsText: String {
    "\(status.underrunCount)"
  }

  var txPacketsText: String {
    "\(captureSnapshot.txPacketCount)"
  }

  var txPacketRateText: String {
    captureSnapshot.txPacketsPerSecond.formatted(.number.precision(.fractionLength(0)))
  }

  var txUnderrunsText: String {
    "\(captureSnapshot.txUnderrunCount)"
  }

  var outputBridgeStatusText: String {
    captureSnapshot.outputBridgeAvailable ? "Available" : "Unavailable"
  }

  var aceTransmitStatusText: String {
    captureSnapshot.aceTransmitState.displayName
  }

  var observedAceFrameShapeText: String {
    captureSnapshot.observedAceFrameShape?.displayText ?? "Waiting"
  }

  var tunnelStatusText: String {
    captureSnapshot.isCapturing ? captureSnapshot.tunnelStatus : captureState
  }

  var aes67TransmitStatusText: String {
    captureSnapshot.aes67TransmitState.displayName
  }

  var aes67SelectedStreamText: String {
    captureSnapshot.aes67SelectedStream
  }

  var aes67DiscoverySourceText: String {
    captureSnapshot.aes67DiscoverySource
  }

  var aes67PtpStatusText: String {
    captureSnapshot.aes67PtpStatus
  }

  var aes67SapStateText: String {
    captureSnapshot.aes67SapState
  }

  var aes67MdnsStateText: String {
    captureSnapshot.aes67MdnsState
  }

  var aes67RtspStateText: String {
    captureSnapshot.aes67RtspState
  }

  var aes67RtpLossText: String {
    "\(captureSnapshot.aes67RtpLossCount)"
  }

  var aes67JitterText: String {
    captureSnapshot.aes67RtpJitterSamples.formatted(.number.precision(.fractionLength(2)))
  }

  var aes67SequenceResetsText: String {
    "\(captureSnapshot.aes67SequenceResetCount)"
  }

  var aes67UnsupportedStreamsText: String {
    "\(captureSnapshot.aes67UnsupportedStreamCount)"
  }

  var aes67LatePacketsText: String {
    "\(captureSnapshot.aes67LatePacketCount)"
  }

  var aes67DuplicatePacketsText: String {
    "\(captureSnapshot.aes67DuplicatePacketCount)"
  }

  var aes67ReorderedPacketsText: String {
    "\(captureSnapshot.aes67ReorderedPacketCount)"
  }

  var aes67ConcealedFramesText: String {
    "\(captureSnapshot.aes67ConcealedFrameCount)"
  }

  var overrunsText: String {
    "\(status.overrunCount)"
  }

  var lastErrorText: String {
    if halSettingsWriteFailed { return "Could not write HAL settings." }
    if !isRunning && hasPendingHALSettings { return "Restart CoreAudio to apply settings." }
    if let captureError = captureSnapshot.lastError {
      return captureError
    }
    return status.lastErrorCode == 0 ? "None" : "\(status.lastErrorCode)"
  }

  var lastDecodeErrorText: String {
    captureSnapshot.lastDecodeError ?? "None"
  }

  var lastTxErrorText: String {
    captureSnapshot.lastTxError ?? "None"
  }

  func toggleCapture() {
    isRunning ? stopCapture() : startCapture()
  }

  func selectInterface(_ interfaceID: String) {
    guard !isInterfaceSelectionDisabled else {
      lastProbeError = "Stop capture and stagebox probe before changing interface"
      return
    }

    selectedInterfaceID = interfaceID
    selectedInterface = interfaceID.isEmpty ? "No interface selected" : interfaceID
    persistSettings()
  }

  func selectProtocolProfile(_ profile: ProtocolProfile) {
    guard !isRunning else {
      lastProbeError = "Stop capture before changing protocol"
      return
    }

    if isProbeActive {
      lastProbeError = "Stop stagebox probe before changing protocol"
      return
    }

    selectedProtocolProfile = profile
    syncStageboxStatus()
    if profile != .gigaAce {
      stageboxController.stop()
    }
    persistSettings()
  }

  func selectAes67Rate(_ rate: Aes67SampleRate) {
    guard selectedProtocolProfile == .aes67, !isRunning else { return }
    selectedAes67Rate = rate
    persistSettings()
  }

  func selectChannelCount(_ channelCount: UInt32) {
    guard !isChannelCountSelectionDisabled,
      channelCountSettings.contains(where: { $0.value == channelCount })
    else { return }
    preferredChannelCount = channelCount
    persistSettings()
  }

  func selectBufferFrames(_ bufferFrames: UInt32) {
    let setting = BufferFrameSetting(value: bufferFrames)
    selectedBufferFrames = setting.value
    persistSettings()
  }

  func setAutoStartCapture(_ enabled: Bool) {
    autoStartCapture = enabled
    persistSettings()
  }

  func refreshCaptureInterfaces() {
    defer { publishRuntimeConfig() }
    switch captureController.listInterfaces() {
    case .success(let interfaces):
      captureInterfaces = interfaces
      guard !isInterfaceSelectionDisabled else {
        return
      }

      if !interfaces.contains(where: { $0.id == selectedInterfaceID }) {
        let preferred = interfaces.first { interface in
          interface.isRunning == true && interface.name.hasPrefix("en")
            && interface.addresses.contains { !$0.contains(":") }
        }
        selectInterface(preferred?.id ?? interfaces.first?.id ?? "")
      }
    case .failure(let error):
      captureInterfaces = []
      selectedInterfaceID = ""
      selectedInterface = "No interface selected"
      lastProbeError = error.localizedDescription
    }
  }

  func startCapture() {
    guard !hasPendingHALSettings else {
      return
    }
    guard !selectedInterfaceID.isEmpty else {
      lastProbeError = "Select a capture interface first"
      return
    }
    captureController.start(
      interfaceName: selectedInterfaceID,
      profile: selectedProtocolProfile,
      aes67Rate: selectedAes67Rate,
      channelCount: captureBridgeChannelCount,
      sourceIpAddress: selectedCaptureInterfaceIPv4,
      sourceMacAddress: selectedCaptureInterface?.macAddress
    )
    selectedInterface = selectedInterfaceID
    poll()
  }

  func stopCapture() {
    captureController.stop()
    poll()
  }

  func toggleDemoTone() {
    demoToneEnabled ? stopDemoTone() : startDemoTone()
  }

  func stageboxProbe() {
    guard !isStageboxProbeDisabled else {
      lastProbeError = "Stagebox probing is only available in GigaACE mode"
      stageboxIdentification = "Disabled in \(selectedProtocolProfile.displayName) mode"
      return
    }

    if isProbeActive {
      pendingProbe = nil
      stageboxController.stop()
      poll()
      return
    }

    probeRequestError = nil
    captureSnapshot = captureController.snapshot
    if hasPendingHALSettings {
      probeRequestError = "Restart CoreAudio to apply settings."
    } else if selectedInterfaceID.isEmpty {
      probeRequestError = "Select a capture interface first"
    } else if isRunning, captureSnapshot.interfaceName != selectedInterfaceID {
      probeRequestError =
        "Capture is active on \(captureSnapshot.interfaceName ?? "another interface")"
    } else if captureSnapshot.state == .stopping {
      probeRequestError = "Capture is stopping. Try again when it stops."
    } else {
      // `poll()` starts the probe once capture runs on this interface.
      pendingProbe = ProbeRequest(
        interfaceName: selectedInterfaceID,
        variant: selectedStageboxVariant,
        duration: probeDurationSeconds
      )
      if !isRunning {
        startCapture()
      }
    }
    poll()
  }

  func showInstallInstructions() {
    guard let scriptURL = installState.scriptPath(for: "Install script") else {
      safetyWarning = "No checkout found. Run install-plugin.sh from a trusted checkout."
      return
    }
    safetyWarning = "Run install-plugin.sh from a trusted checkout, then restart CoreAudio."
    NSWorkspace.shared.activateFileViewerSelecting([scriptURL])
  }

  func exportDiagnostics() {
    let generatedAt = Date()
    let savePanel = NSSavePanel()
    savePanel.allowedContentTypes = [.plainText]
    savePanel.canCreateDirectories = true
    savePanel.isExtensionHidden = false
    savePanel.nameFieldStringValue = DiagnosticsExporter.defaultFilename(generatedAt: generatedAt)
    savePanel.title = "Export OpenSoundcard Diagnostics"

    savePanel.begin { [weak self] response in
      Task { @MainActor in
        guard let self else {
          return
        }

        guard response == .OK, let outputURL = savePanel.url else {
          self.diagnosticsExportStatus = "Export cancelled"
          return
        }

        self.diagnosticsExportStatus = "Collecting diagnostics..."
        let snapshotBase = self.diagnosticsSnapshot(generatedAt: generatedAt, logLines: [])

        DispatchQueue.global(qos: .userInitiated).async {
          var snapshot = snapshotBase
          snapshot.logLines = DiagnosticsExporter.collectLastLogLines(limit: 200)

          do {
            try DiagnosticsExporter.write(snapshot, to: outputURL)
            DispatchQueue.main.async {
              Task { @MainActor in
                self.diagnosticsExportStatus = "Exported \(outputURL.lastPathComponent)"
                NSWorkspace.shared.activateFileViewerSelecting([outputURL])
              }
            }
          } catch {
            DispatchQueue.main.async {
              Task { @MainActor in
                self.diagnosticsExportStatus =
                  "Diagnostics export failed: \(error.localizedDescription)"
              }
            }
          }
        }
      }
    }
  }

  func openLogs() {
    let logsURL = FileManager.default.homeDirectoryForCurrentUser
      .appendingPathComponent("Library/Logs")
    NSWorkspace.shared.open(logsURL)
  }

  private func startDemoTone() {
    demoToneEnabled = true
    publishRuntimeConfig()
    poll()
  }

  private func stopDemoTone() {
    demoToneEnabled = false
    publishRuntimeConfig()
    poll()
  }

  private func poll() {
    refreshInstallState()

    captureSnapshot = captureController.snapshot
    let snapshot = halBridge.status()
    bridgeConnected = snapshot != nil
    status = snapshot ?? .empty
    reconcileProbeWithCapture()
    syncStageboxStatus()

    updateRates()
  }

  private func updateRates() {
    packetsPerSecond = captureSnapshot.packetsPerSecond
    decodedFramesPerSecond = captureSnapshot.decodedFramesPerSecond
  }

  /// Probe frames go out only while capture runs and counts the replies.
  private func reconcileProbeWithCapture() {
    let captureFailure = captureSnapshot.lastError.map { "Capture failed: \($0)" }
    if let request = pendingProbe {
      switch captureSnapshot.state {
      case .starting:
        return
      case .capturing where captureSnapshot.interfaceName == request.interfaceName:
        pendingProbe = nil
        probeBaseline = (captureSnapshot.runID, captureSnapshot.consoleResponseCount)
        probeSawResponse = false
        stageboxController.start(
          interfaceName: request.interfaceName,
          variant: request.variant,
          duration: request.duration
        )
      default:
        pendingProbe = nil
        probeRequestError = captureFailure ?? "Capture stopped before the probe started"
      }
      return
    }

    let probeState = stageboxController.snapshot.state
    if probeState == .starting || probeState == .transmitting,
      captureSnapshot.state != .capturing
    {
      stageboxController.stop()
      probeRequestError = captureFailure ?? "Capture stopped during the probe"
    }
  }

  /// Derived from the current capture and probe snapshots on every poll.
  private func syncStageboxStatus() {
    let probe = stageboxController.snapshot
    var next = StageboxStatusModel()
    next.responseCount = captureSnapshot.consoleResponseCount
    next.lastConsoleMAC = captureSnapshot.lastConsoleMAC
    next.allenHeathOUIDetected = captureSnapshot.allenHeathOUIDetected
    next.lastResponseDate = captureSnapshot.lastConsoleResponseDate
    next.transmittedFrames = probe.transmittedFrames
    next.activeVariant = pendingProbe?.variant ?? probe.variant ?? selectedStageboxVariant

    // Only replies seen by the same capture run since the probe started count.
    // The result is kept when capture restarts later.
    if let probeBaseline, probeBaseline.runID == captureSnapshot.runID,
      captureSnapshot.consoleResponseCount > probeBaseline.count
    {
      probeSawResponse = true
    }

    if pendingProbe != nil {
      next.state = .waitingForCapture
    } else if let probeRequestError {
      next.state = .error(probeRequestError)
    } else {
      switch probe.state {
      case .idle:
        // Console frames seen without a probe are not a response to one.
        next.state = .disabled
      case .starting, .transmitting:
        next.state = .probing
        next.probeEndsAt = probe.endsAt
      case .stopping:
        next.state = .stopping
        next.probeEndsAt = probe.endsAt
      case .finished:
        next.state = probeSawResponse ? .responding : .noResponse
      case .error(let message):
        next.state = .error(message)
      }
    }

    if case .error(let message) = next.state {
      next.lastError = message
    } else {
      next.lastError = captureSnapshot.lastError
    }

    stageboxStatus = next
    stageboxIdentification =
      isStageboxProbeDisabled
      ? "Disabled in \(selectedProtocolProfile.displayName) mode" : stageboxStatus.state.displayName
    activeVariant = stageboxStatus.activeVariant?.displayName ?? "None"
    consoleResponseFrames = stageboxStatus.responseCount
    lastConsoleMAC = stageboxStatus.lastConsoleMAC ?? "None"
    allenHeathOUIDetected = stageboxStatus.allenHeathOUIDetected
    lastResponseAge = stageboxStatus.responseAgeText
    lastProbeError = stageboxStatus.lastError ?? "None"
    safetyWarning =
      isStageboxProbeDisabled
      ? "\(selectedProtocolProfile.displayName) mode: stagebox probing disabled"
      : StageboxStatusModel.safetyWarning
  }

  private func refreshInstallState() {
    installState = deviceInstallController.inspect(
      repositoryRoot: repositoryRoot(),
      expectedVersion: appVersion
    )
    pluginInstalled = installState.pluginInstalled
    deviceLoaded = installState.deviceVisible
  }

  private var appVersion: String {
    Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
      ?? "0.2.1"
  }

  private var selectedCaptureInterface: CaptureInterface? {
    captureInterfaces.first { $0.id == selectedInterfaceID }
  }

  private var selectedCaptureInterfaceIPv4: String? {
    selectedCaptureInterface?.addresses.first { address in
      address.split(separator: ".").count == 4 && !address.contains(":")
    }
  }

  private var activeSampleRate: Double {
    bridgeConnected ? status.sampleRate : currentSettings.sampleRate
  }

  private var activeProtocolProfile: ProtocolProfile {
    bridgeConnected ? status.protocolProfile : selectedProtocolProfile
  }

  private var activeChannelCount: UInt32 {
    bridgeConnected ? status.channelCount : selectedChannelCount
  }

  private var activeInputChannelCount: UInt32 {
    bridgeConnected ? status.inputChannelCount : activeChannelCount
  }

  private var activeOutputChannelCount: UInt32 {
    if status.outputChannelCount > 0 {
      return status.outputChannelCount
    }
    if activeProtocolProfile == .aes67 || activeProtocolProfile == .tunnel {
      return selectedChannelCount
    }
    return activeProtocolProfile.outputChannelCount
  }

  private var activeBufferFrames: UInt32 {
    bridgeConnected ? status.capacityFrames : selectedBufferFrames
  }

  private var captureBridgeChannelCount: UInt32 {
    selectedProtocolProfile == .aceClassic
      ? selectedProtocolProfile.inputChannelCount : selectedChannelCount
  }

  private var currentSettings: ManagerSettings {
    ManagerSettings(
      selectedInterfaceID: selectedInterfaceID,
      protocolProfile: selectedProtocolProfile,
      aes67Rate: selectedAes67Rate,
      channelCount: ChannelCountSetting(value: preferredChannelCount),
      bufferFrames: BufferFrameSetting(value: selectedBufferFrames),
      autoStartCapture: autoStartCapture
    )
  }

  private func persistSettings() {
    currentSettings.save()
    publishRuntimeConfig()
  }

  /// Also the retry action after a failed write.
  func publishRuntimeConfig() {
    // Keep the user's channel preference when a higher rate needs smaller packets.
    var applied = currentSettings
    applied.channelCount = ChannelCountSetting(value: selectedChannelCount)
    halSettingsWriteFailed = !halBridge.writeRuntimeConfig(
      settings: applied, demoToneEnabled: demoToneEnabled)
  }

  private var selectedInterfaceDiagnosticsText: String {
    guard let selectedCaptureInterface else {
      return selectedInterface
    }
    return selectedCaptureInterface.diagnosticsLines.joined(separator: "\n")
  }

  private func diagnosticsSnapshot(generatedAt: Date, logLines: [String]) -> DiagnosticsSnapshot {
    DiagnosticsSnapshot(
      generatedAt: generatedAt,
      macOSVersion: ProcessInfo.processInfo.operatingSystemVersionString,
      appVersion: appVersion,
      installState: installState,
      abletonValidationNotes: abletonValidationNotes,
      selectedNetworkInterface: selectedInterfaceDiagnosticsText,
      streamStatus: [
        "FFI: \(ffiAvailability)",
        "Settings apply state: \(settingsApplyStateText)",
        "Capture state: \(captureState)",
        "Selected protocol: \(selectedProtocolProfile.diagnosticsName)",
        "Active protocol: \(activeProtocolProfile.diagnosticsName)",
        "Profile status: \(profileStatusText)",
        "Sample rate: \(sampleRateText)",
        "Target sample rate: \(selectedSampleRateText)",
        "AES67 stream layout: \(selectedProtocolProfile == .aes67 ? aes67LayoutText : "Inactive")",
        "Pending channels: \(selectedChannelCountText)",
        "Active channels: \(channelsText)",
        "Input channels: \(inputChannelsText)",
        "Output channels: \(outputChannelsText)",
        "Pending buffer: \(selectedBufferFramesText)",
        "Active buffer: \(activeBufferFramesText)",
        "Pending latency: \(selectedLatencyText)",
        "Active latency: \(activeLatencyText)",
        "Auto-start capture: \(autoStartCapture ? "Enabled" : "Disabled")",
        "Encoding: \(encodingText)",
        "Packets/sec: \(packetsPerSecondText)",
        "Decoded frames/sec: \(decodedFramesPerSecondText)",
        "TX packets/sec: \(txPacketRateText)",
        "TX packets: \(txPacketsText)",
        "TX underruns: \(txUnderrunsText)",
        "Output FIFO: \(outputBridgeStatusText)",
        "ACE TX state: \(aceTransmitStatusText)",
        "Observed ACE frame shape: \(observedAceFrameShapeText)",
        "Tunnel: \(tunnelStatusText)",
        "AES67 TX state: \(aes67TransmitStatusText)",
        "AES67 selected stream: \(aes67SelectedStreamText)",
        "AES67 discovery source: \(aes67DiscoverySourceText)",
        "AES67 PTP: \(aes67PtpStatusText)",
        "AES67 SAP: \(aes67SapStateText)",
        "AES67 mDNS: \(aes67MdnsStateText)",
        "AES67 RTSP: \(aes67RtspStateText)",
        "AES67 RTP loss: \(aes67RtpLossText)",
        "AES67 jitter: \(aes67JitterText)",
        "AES67 sequence resets: \(aes67SequenceResetsText)",
        "AES67 unsupported streams: \(aes67UnsupportedStreamsText)",
        "AES67 late packets: \(aes67LatePacketsText)",
        "AES67 duplicate packets: \(aes67DuplicatePacketsText)",
        "AES67 reordered packets: \(aes67ReorderedPacketsText)",
        "AES67 concealed frames: \(aes67ConcealedFramesText)",
        "Buffer fill estimate: \(fillEstimateText)",
        "Read index: \(readIndexText)",
        "Write index: \(writeIndexText)",
        "Underruns: \(underrunsText)",
        "Overruns: \(overrunsText)",
        "Last decode error: \(lastDecodeErrorText)",
        "Last TX error: \(lastTxErrorText)",
        "Last error: \(lastErrorText)",
      ],
      stageboxIdentification: [
        "Identification: \(stageboxIdentification)",
        "Active variant: \(activeVariant)",
        "Probe remaining: \(probeRemainingText)",
        "Transmitted frames: \(transmittedFramesText)",
        "Console response frames: \(consoleResponseFramesText)",
        "Last console MAC: \(lastConsoleMAC)",
        "Allen & Heath OUI detected: \(allenHeathOUIDetectedText)",
        "Last response age: \(lastResponseAgeText)",
        "Last probe error: \(lastProbeError)",
        "Safety warning: \(safetyWarning)",
      ],
      logLines: logLines
    )
  }

  private func repositoryRoot() -> URL {
    var probeURL = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
    for _ in 0..<8 {
      if FileManager.default.fileExists(atPath: probeURL.appendingPathComponent("Cargo.toml").path)
      {
        return probeURL
      }
      probeURL.deleteLastPathComponent()
    }

    return URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
  }
}

extension EngineStatus {
  fileprivate static var empty: EngineStatus {
    EngineStatus(
      state: .stopped,
      sampleRate: ProtocolProfile.gigaAce.defaultSampleRate,
      channelCount: 64,
      capacityFrames: 256,
      readIndex: 0,
      writeIndex: 0,
      packetCount: 0,
      decodedFrameCount: 0,
      underrunCount: 0,
      overrunCount: 0,
      lastErrorCode: 0,
      protocolProfile: .gigaAce,
      inputChannelCount: 64,
      outputChannelCount: 0,
      txPacketCount: 0,
      txUnderrunCount: 0
    )
  }
}

struct ManagerSettings: Equatable {
  var selectedInterfaceID: String
  var protocolProfile: ProtocolProfile
  var aes67Rate: Aes67SampleRate
  var sampleRate: Double {
    protocolProfile == .aes67 ? Double(aes67Rate.rawValue) : protocolProfile.defaultSampleRate
  }
  var channelCount: ChannelCountSetting
  var bufferFrames: BufferFrameSetting
  var autoStartCapture: Bool

  static func load(defaults: UserDefaults = .standard) -> Self {
    let savedChannelCount = defaults.integer(forKey: Keys.channelCount)
    let savedBufferFrames = defaults.integer(forKey: Keys.bufferFrames)
    let savedProtocol = defaults.integer(forKey: Keys.protocolProfile)
    return ManagerSettings(
      selectedInterfaceID: defaults.string(forKey: Keys.selectedInterfaceID) ?? "",
      protocolProfile: ProtocolProfile(rawValue: Int32(savedProtocol)) ?? .gigaAce,
      aes67Rate: UInt32(exactly: defaults.integer(forKey: Keys.aes67Rate))
        .flatMap(Aes67SampleRate.init(rawValue:)) ?? .khz48,
      channelCount: ChannelCountSetting(value: Self.unsigned(savedChannelCount)),
      bufferFrames: BufferFrameSetting(value: Self.unsigned(savedBufferFrames)),
      autoStartCapture: defaults.bool(forKey: Keys.autoStartCapture)
    )
  }

  func save(defaults: UserDefaults = .standard) {
    defaults.set(selectedInterfaceID, forKey: Keys.selectedInterfaceID)
    defaults.set(Int(protocolProfile.rawValue), forKey: Keys.protocolProfile)
    defaults.set(Int(aes67Rate.rawValue), forKey: Keys.aes67Rate)
    defaults.set(Int(channelCount.value), forKey: Keys.channelCount)
    defaults.set(Int(bufferFrames.value), forKey: Keys.bufferFrames)
    defaults.set(autoStartCapture, forKey: Keys.autoStartCapture)
  }

  private enum Keys {
    static let selectedInterfaceID = "OpenSoundcard.SelectedInterfaceID"
    static let protocolProfile = "OpenSoundcard.ProtocolProfile"
    static let aes67Rate = "OpenSoundcard.AES67SampleRate"
    static let channelCount = "OpenSoundcard.ChannelCount"
    static let bufferFrames = "OpenSoundcard.BufferFrames"
    static let autoStartCapture = "OpenSoundcard.AutoStartCapture"
  }

  private static func unsigned(_ value: Int) -> UInt32 {
    value > 0 ? UInt32(value) : 0
  }
}

struct ChannelCountSetting: Identifiable, Hashable {
  static let all = allValues.map(ChannelCountSetting.init(value:))

  let value: UInt32

  var id: UInt32 {
    value
  }

  var label: String {
    "\(value)"
  }

  init(value: UInt32) {
    self.value = Self.allValues.contains(value) ? value : 64
  }

  private static let allValues: [UInt32] = [2, 8, 16, 32, 64, 128]
}

struct BufferFrameSetting: Identifiable, Hashable {
  static let all = [64, 128, 256, 512, 1024, 2048].map(BufferFrameSetting.init(value:))

  let value: UInt32

  var id: UInt32 {
    value
  }

  var label: String {
    "\(value)"
  }

  func latencyText(sampleRate: Double) -> String {
    let milliseconds = Double(value) * 1000.0 / sampleRate
    return "\(milliseconds.formatted(.number.precision(.fractionLength(2)))) ms"
  }

  init(value: UInt32) {
    self.value = Self.allValues.contains(value) ? value : 256
  }

  private static let allValues: Set<UInt32> = [64, 128, 256, 512, 1024, 2048]
}
