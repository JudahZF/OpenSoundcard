import AppKit
import Foundation
import UniformTypeIdentifiers

@MainActor
final class StatusModel: ObservableObject {
  @Published private(set) var pluginInstalled = false
  @Published private(set) var deviceLoaded = false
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
  @Published private(set) var selectedChannelCount: UInt32 = 64
  @Published private(set) var selectedBufferFrames: UInt32 = 256
  @Published private(set) var autoStartCapture = false
  @Published var abletonValidationNotes = ""
  @Published var selectedStageboxVariantID: UInt8 = 1
  @Published var probeDurationSeconds: Double = 10

  private let halBridge = OpenSoundcardHALBridge()
  private let deviceInstallController = DeviceInstallController()
  private let captureController = CaptureController()
  private let stageboxController = StageboxIdentityController()
  private var captureSnapshot = CaptureControllerSnapshot()
  private var stageboxStatus = StageboxStatusModel()
  private var pollTimer: Timer?

  init() {
    let settings = ManagerSettings.load()
    selectedInterfaceID = settings.selectedInterfaceID
    selectedInterface =
      settings.selectedInterfaceID.isEmpty
      ? "No interface selected"
      : settings.selectedInterfaceID
    selectedChannelCount = settings.channelCount.value
    selectedBufferFrames = settings.bufferFrames.value
    autoStartCapture = settings.autoStartCapture

    publishRuntimeConfig()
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
  }

  var ffiAvailability: String {
    halBridge.availabilityMessage
  }

  var ffiTone: StatusTone {
    halBridge.statusAvailable ? .good : .warning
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
    let sampleRate = status.sampleRate > 0 ? status.sampleRate : ManagerSettings.nativeSampleRate
    return "\(Int(sampleRate / 1000)) kHz"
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
    BufferFrameSetting(value: selectedBufferFrames).latencyText
  }

  var activeLatencyText: String {
    BufferFrameSetting(value: activeBufferFrames).latencyText
  }

  var encodingText: String {
    "32-bit float CoreAudio"
  }

  var settingsApplyStateText: String {
    guard halBridge.statusAvailable else {
      return "Pending HAL connection"
    }
    return hasPendingHALSettings ? "Restart CoreAudio to apply" : "Applied"
  }

  var hasPendingHALSettings: Bool {
    guard halBridge.statusAvailable else {
      return false
    }
    return activeChannelCount != selectedChannelCount || activeBufferFrames != selectedBufferFrames
      || Int(activeSampleRate.rounded()) != Int(ManagerSettings.nativeSampleRate)
  }

  var channelCountSettings: [ChannelCountSetting] {
    ChannelCountSetting.all
  }

  var bufferFrameSettings: [BufferFrameSetting] {
    BufferFrameSetting.all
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
      halBridge.statusAvailable ? .neutral : .warning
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
      "Start Stagebox Probe"
    }
  }

  var stageboxProbeSystemImage: String {
    stageboxController.snapshot.state.isActive ? "stop.fill" : "dot.radiowaves.left.and.right"
  }

  var isInterfaceSelectionDisabled: Bool {
    isRunning || stageboxController.snapshot.state.isActive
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
    let fill = min(Double(fillFrames) / Double(status.capacityFrames), 1.0)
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

  var overrunsText: String {
    "\(status.overrunCount)"
  }

  var lastErrorText: String {
    if let captureError = captureSnapshot.lastError {
      return captureError
    }
    return status.lastErrorCode == 0 ? "None" : "\(status.lastErrorCode)"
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

  func selectChannelCount(_ channelCount: UInt32) {
    let setting = ChannelCountSetting(value: channelCount)
    selectedChannelCount = setting.value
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
    switch captureController.listInterfaces() {
    case .success(let interfaces):
      captureInterfaces = interfaces
      guard !isInterfaceSelectionDisabled else {
        return
      }

      if selectedInterfaceID.isEmpty, let first = interfaces.first {
        selectInterface(first.id)
      } else if !selectedInterfaceID.isEmpty,
        !interfaces.contains(where: { $0.id == selectedInterfaceID })
      {
        selectInterface(interfaces.first?.id ?? "")
      }
    case .failure(let error):
      captureInterfaces = []
      selectedInterfaceID = ""
      selectedInterface = "No interface selected"
      lastProbeError = error.localizedDescription
    }
  }

  func startCapture() {
    guard !selectedInterfaceID.isEmpty else {
      lastProbeError = "Select a capture interface first"
      return
    }
    captureController.start(
      interfaceName: selectedInterfaceID, channelCount: captureBridgeChannelCount)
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
    if stageboxController.snapshot.state.isActive {
      stageboxController.stop()
      poll()
      return
    }

    guard !selectedInterfaceID.isEmpty else {
      lastProbeError = "Select a capture interface first"
      stageboxIdentification = "Error"
      return
    }

    if !isRunning {
      startCapture()
    } else if captureSnapshot.interfaceName != selectedInterfaceID {
      lastProbeError =
        "Capture is active on \(captureSnapshot.interfaceName ?? "another interface")"
      stageboxIdentification = "Error"
      return
    }

    let variant = selectedStageboxVariant
    stageboxStatus = StageboxStatusModel(
      state: .probing,
      activeVariant: variant,
      lastError: nil,
      probeEndsAt: Date().addingTimeInterval(probeDurationSeconds)
    )
    safetyWarning = StageboxStatusModel.safetyWarning
    stageboxController.start(
      interfaceName: selectedInterfaceID,
      variant: variant,
      duration: probeDurationSeconds
    )
    poll()
  }

  func showInstallInstructions() {
    let scriptURL =
      installState.scriptPath(for: "Install script")
      ?? repositoryRoot()
      .appendingPathComponent("platform/macos/scripts/install-plugin.sh")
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
    status = halBridge.status() ?? .empty
    syncStageboxStatus()

    updateRates()
  }

  private func updateRates() {
    packetsPerSecond = captureSnapshot.packetsPerSecond
    decodedFramesPerSecond = captureSnapshot.decodedFramesPerSecond
  }

  private func syncStageboxStatus() {
    let probe = stageboxController.snapshot
    var next = stageboxStatus
    next.responseCount = captureSnapshot.consoleResponseCount
    next.lastConsoleMAC = captureSnapshot.lastConsoleMAC
    next.allenHeathOUIDetected = captureSnapshot.allenHeathOUIDetected
    next.lastResponseDate = captureSnapshot.lastConsoleResponseDate
    next.transmittedFrames = probe.transmittedFrames

    if let variant = probe.variant {
      next.activeVariant = variant
    } else if next.activeVariant == nil {
      next.activeVariant = selectedStageboxVariant
    }

    switch probe.state {
    case .idle:
      next.state = next.responseCount > 0 ? .responding : .disabled
      next.probeEndsAt = nil
    case .starting, .transmitting:
      next.state = .probing
      next.probeEndsAt = probe.endsAt
    case .stopping:
      next.state = .stopping
      next.probeEndsAt = probe.endsAt
    case .finished:
      next.state = next.responseCount > 0 ? .responding : .noResponse
      next.probeEndsAt = nil
    case .error(let message):
      next.state = .error(message)
      next.lastError = message
      next.probeEndsAt = nil
    }

    if let captureError = captureSnapshot.lastError {
      next.lastError = captureError
    }

    stageboxStatus = next
    stageboxIdentification = stageboxStatus.state.displayName
    activeVariant = stageboxStatus.activeVariant?.displayName ?? "None"
    consoleResponseFrames = stageboxStatus.responseCount
    lastConsoleMAC = stageboxStatus.lastConsoleMAC ?? "None"
    allenHeathOUIDetected = stageboxStatus.allenHeathOUIDetected
    lastResponseAge = stageboxStatus.responseAgeText
    lastProbeError = stageboxStatus.lastError ?? "None"
    safetyWarning = StageboxStatusModel.safetyWarning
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
      ?? "0.1.0"
  }

  private var selectedCaptureInterface: CaptureInterface? {
    captureInterfaces.first { $0.id == selectedInterfaceID }
  }

  private var activeSampleRate: Double {
    status.sampleRate > 0 ? status.sampleRate : ManagerSettings.nativeSampleRate
  }

  private var activeChannelCount: UInt32 {
    status.channelCount > 0 ? status.channelCount : selectedChannelCount
  }

  private var activeBufferFrames: UInt32 {
    status.capacityFrames > 0 ? status.capacityFrames : selectedBufferFrames
  }

  private var captureBridgeChannelCount: UInt32 {
    activeChannelCount
  }

  private var currentSettings: ManagerSettings {
    ManagerSettings(
      selectedInterfaceID: selectedInterfaceID,
      channelCount: ChannelCountSetting(value: selectedChannelCount),
      bufferFrames: BufferFrameSetting(value: selectedBufferFrames),
      autoStartCapture: autoStartCapture
    )
  }

  private func persistSettings() {
    currentSettings.save()
    publishRuntimeConfig()
  }

  private func publishRuntimeConfig() {
    halBridge.writeRuntimeConfig(settings: currentSettings, demoToneEnabled: demoToneEnabled)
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
        "Sample rate: \(sampleRateText)",
        "Native sample rate: \(Int(ManagerSettings.nativeSampleRate / 1000)) kHz",
        "Pending channels: \(selectedChannelCountText)",
        "Active channels: \(channelsText)",
        "Pending buffer: \(selectedBufferFramesText)",
        "Active buffer: \(activeBufferFramesText)",
        "Pending latency: \(selectedLatencyText)",
        "Active latency: \(activeLatencyText)",
        "Auto-start capture: \(autoStartCapture ? "Enabled" : "Disabled")",
        "Encoding: \(encodingText)",
        "Packets/sec: \(packetsPerSecondText)",
        "Decoded frames/sec: \(decodedFramesPerSecondText)",
        "Buffer fill estimate: \(fillEstimateText)",
        "Read index: \(readIndexText)",
        "Write index: \(writeIndexText)",
        "Underruns: \(underrunsText)",
        "Overruns: \(overrunsText)",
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
      sampleRate: ManagerSettings.nativeSampleRate,
      channelCount: 64,
      capacityFrames: 256,
      readIndex: 0,
      writeIndex: 0,
      packetCount: 0,
      decodedFrameCount: 0,
      underrunCount: 0,
      overrunCount: 0,
      lastErrorCode: 0
    )
  }
}

struct ManagerSettings: Equatable {
  static let nativeSampleRate = 96_000.0

  var selectedInterfaceID: String
  var channelCount: ChannelCountSetting
  var bufferFrames: BufferFrameSetting
  var autoStartCapture: Bool

  static func load(defaults: UserDefaults = .standard) -> Self {
    let savedChannelCount = defaults.integer(forKey: Keys.channelCount)
    let savedBufferFrames = defaults.integer(forKey: Keys.bufferFrames)
    return ManagerSettings(
      selectedInterfaceID: defaults.string(forKey: Keys.selectedInterfaceID) ?? "",
      channelCount: ChannelCountSetting(value: Self.unsigned(savedChannelCount)),
      bufferFrames: BufferFrameSetting(value: Self.unsigned(savedBufferFrames)),
      autoStartCapture: defaults.bool(forKey: Keys.autoStartCapture)
    )
  }

  func save(defaults: UserDefaults = .standard) {
    defaults.set(selectedInterfaceID, forKey: Keys.selectedInterfaceID)
    defaults.set(Int(channelCount.value), forKey: Keys.channelCount)
    defaults.set(Int(bufferFrames.value), forKey: Keys.bufferFrames)
    defaults.set(autoStartCapture, forKey: Keys.autoStartCapture)
  }

  private enum Keys {
    static let selectedInterfaceID = "OpenSoundcard.SelectedInterfaceID"
    static let channelCount = "OpenSoundcard.ChannelCount"
    static let bufferFrames = "OpenSoundcard.BufferFrames"
    static let autoStartCapture = "OpenSoundcard.AutoStartCapture"
  }

  private static func unsigned(_ value: Int) -> UInt32 {
    value > 0 ? UInt32(value) : 0
  }
}

struct ChannelCountSetting: Identifiable, Hashable {
  static let all = [2, 8, 16, 32, 64].map(ChannelCountSetting.init(value:))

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

  private static let allValues: Set<UInt32> = [2, 8, 16, 32, 64]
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

  var latencyText: String {
    let milliseconds = Double(value) * 1000.0 / ManagerSettings.nativeSampleRate
    return "\(milliseconds.formatted(.number.precision(.fractionLength(2)))) ms"
  }

  init(value: UInt32) {
    self.value = Self.allValues.contains(value) ? value : 256
  }

  private static let allValues: Set<UInt32> = [64, 128, 256, 512, 1024, 2048]
}
