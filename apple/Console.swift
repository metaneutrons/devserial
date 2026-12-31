// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
import SwiftUI

private enum ConsoleMode: String, CaseIterable, Identifiable {
  case lines
  case hex
  case terminal
  case raw
  var id: String { rawValue }
  var title: LocalizedStringKey {
    switch self {
    case .lines: return "Lines"
    case .hex: return "Hex"
    case .terminal: return "Terminal"
    case .raw: return "Raw bytes"
    }
  }
}

private enum InputMode: String, CaseIterable, Identifiable {
  case text
  case hex
  case raw
  var id: String { rawValue }
  var title: LocalizedStringKey {
    switch self {
    case .text: return "Text"
    case .hex: return "Hex"
    case .raw: return "Raw"
    }
  }
}

private enum ConsoleSheet: String, Identifiable {
  case settings
  case preferences
  case exportCapture
  case history
  case transfer
  case flash
  case signals
  case macro
  case diagnostics
  case daemon
  case clearCapture
  case deleteLines
  var id: String { rawValue }
}

private struct DeleteTarget {
  let side: String
  let lineID: Int64
  let through: Int64?
  let anchor: String
  let count: Int
}

struct Console: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.horizontalSizeClass) private var horizontalSizeClass
  @AppStorage("monitor.ending") private var ending = "CR"
  @AppStorage("monitor.times") private var times = true
  @AppStorage("monitor.fontSize") private var fontSize = 13.0
  @AppStorage("monitor.autoFollow") private var autoFollow = true

  @State private var command = ""
  @State private var mode: ConsoleMode = .lines
  @State private var inputMode: InputMode = .text
  @State private var showSearch = false
  @State private var showDisconnect = false
  @State private var showEndingPicker = false
  @State private var pendingCaptureSummary: (lines: Int, bytes: Int)?
  @State private var pendingDelete: DeleteTarget?
  @State private var pendingMacro = ""
  @State private var showMacroConfirmation = false
  @State private var scrollRevision = 0
  @State private var scrollTarget: Int64?
  @State private var displayFloorID: Int64 = 0
  @State private var activeSheet: ConsoleSheet?
  @State private var inputError: String?
  @State private var controlCodes = true
  @FocusState private var inputFocused: Bool
  @FocusState private var searchFocused: Bool

  private var isPhone: Bool { horizontalSizeClass == .compact }
  private var items: [Line] {
    let rows = m.query.isEmpty ? m.lines : m.results
    return rows.filter { $0.id > displayFloorID }
  }

  private var shareText: String {
    items.map { displayText($0) }.joined(separator: "\n")
  }

  private var disabledActions: Set<String> {
    var disabled: Set<String> = []
    if m.session.isEmpty {
      disabled.formUnion([
        "pause", "export", "reconnect", "disconnect", "history", "input", "settings", "macro",
        "signals", "reset", "bootloader", "flash", "transfer", "terminal", "erase", "daemon",
      ])
    }
    if m.busy {
      disabled.formUnion([
        "pause", "reconnect", "disconnect", "export", "settings", "macro", "signals", "reset",
        "bootloader", "flash", "transfer", "erase",
      ])
    }
    if m.state != "connected" {
      disabled.formUnion([
        "disconnect", "macro", "signals", "reset", "bootloader", "flash", "transfer", "break",
      ])
    }
    if m.demo {
      disabled.formUnion(["macro", "signals", "reset", "bootloader", "flash", "transfer", "break"])
    }
    if items.isEmpty { disabled.insert("copy") }
    if m.query.isEmpty || items.isEmpty { disabled.insert("next") }
    if m.query.isEmpty { disabled.insert("resetSearch") }
    if m.remote { disabled.insert("flash") }
    if m.secret { disabled.insert("history") }
    #if os(iOS)
      disabled.insert("flash")
    #endif
    return disabled
  }

  private var checkedActions: Set<String> {
    var checked: Set<String> = []
    if m.paused { checked.insert("pause") }
    if times { checked.insert("timestamps") }
    if mode == .hex { checked.insert("hex") }
    if mode == .terminal { checked.insert("terminal") }
    if mode == .raw { checked.insert("raw") }
    if controlCodes { checked.insert("controls") }
    return checked
  }

  @ViewBuilder private var mainContent: some View {
    VStack(spacing: 0) {
      statusHeader
      if let error = m.error {
        Notice(reason: error).padding(.horizontal)
      } else if !m.detail.isEmpty {
        Notice(reason: m.detail).padding(.horizontal)
      }
      if m.state == "offline" {
        Button("Reconnect") { m.action("reconnect") }.padding(.bottom)
      } else if m.state == "retrying" && m.detail.isEmpty {
        Text("Check the cable or network. The monitor will try again.")
          .font(.callout).padding(.bottom)
      }

      Divider()
      switch mode {
      case .terminal:
        TerminalPane()
      case .raw:
        RawBytesPane()
      case .lines, .hex:
        log
      }
      if mode != .terminal {
        Divider()
        if !m.prompt.isEmpty && !m.paused {
          Text(m.prompt).font(.system(size: fontSize, design: .monospaced))
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal).padding(.top, 8)
        }
        composer
      }
    }
    .navigationTitle(m.demo ? String(localized: "Demo device") : m.port)
    #if os(iOS)
      .navigationBarTitleDisplayMode(.inline)
    #endif
  }

  var body: some View {
    Group {
      #if os(macOS)
        if #available(macOS 13.0, *) {
          mainContent.toolbar(id: "serial-console") { modernToolbar }
        } else {
          mainContent.toolbar { legacyToolbar }
        }
      #else
        mainContent.toolbar { mobileToolbar }
      #endif
    }
    .focusedSceneValue(
      \.monitorActions,
      MonitorActions(disabled: disabledActions, checked: checkedActions, run: handle)
    )
    .sheet(item: $activeSheet) { sheet in
      Group {
        switch sheet {
        case .settings:
          SerialSettingsPane()
        case .exportCapture:
          CaptureExport(visible: shareText)
        case .preferences:
          MonitorPreferences()
        case .history:
          HistoryPane { chosen in
            command = chosen
            mode = .lines
            inputFocused = true
          }
        case .transfer:
          TransferPane()
        case .flash:
          FlashPane()
        case .signals:
          SignalsPane()
        case .macro:
          MacroPane()
        case .diagnostics:
          DiagnosticsPane()
        case .daemon:
          DaemonPane()
        case .clearCapture:
          if let summary = pendingCaptureSummary {
            CaptureClearPane(lineCount: summary.lines, byteCount: summary.bytes) { archive in
              clearCapture(archive: archive)
              activeSheet = nil
            }
          } else {
            ProgressView("Reading capture summary…").padding()
          }
        case .deleteLines:
          if let target = pendingDelete {
            DeleteLinesPane(
              side: target.side, lineID: target.lineID, count: target.count, anchor: target.anchor
            ) { archive in
              deleteLines(target, archive: archive)
              activeSheet = nil
            }
          } else {
            ProgressView("Counting captured lines…").padding()
          }
        }
      }
      .environmentObject(m)
      #if os(macOS)
        .frame(minWidth: 480, idealWidth: 540)
      #endif
    }
    .confirmationDialog("Disconnect?", isPresented: $showDisconnect, titleVisibility: .visible) {
      Button("Disconnect", role: .destructive) { m.action("disconnect") }
      Button("Cancel", role: .cancel) {}
    } message: {
      Text("This stops the connection for everyone using this session.")
    }
    .confirmationDialog(
      "Choose a line ending", isPresented: $showEndingPicker, titleVisibility: .visible
    ) {
      ForEach(["CR", "LF", "CRLF", "None"], id: \.self) { value in
        Button(value) { ending = value }
      }
    }
    .confirmationDialog(
      "Run device action?", isPresented: $showMacroConfirmation, titleVisibility: .visible
    ) {
      Button(pendingMacro == "reset" ? "Reset Device" : "Enter Bootloader", role: .destructive) {
        m.action("macro", ["name": pendingMacro])
      }
      Button("Cancel", role: .cancel) { pendingMacro = "" }
    } message: {
      Text("This changes the device state and can interrupt its current operation.")
    }
    .task(id: m.query) {
      let query = m.query
      m.results = []
      scrollTarget = nil
      guard !query.isEmpty else { return }
      do {
        try await Task.sleep(nanoseconds: 250_000_000)
        let reply = try await m.call("search", ["query": query])
        try Task.checkCancellation()
        m.results = reply.lines ?? []
      } catch {
        if !Task.isCancelled { m.error = error.localizedDescription }
      }
    }
    .monitorChange(of: m.session) { _ in
      displayFloorID = 0
      m.query = ""
      m.results = []
      mode = .lines
    }
    .monitorChange(of: m.secret) { _ in command = "" }
  }

  private var statusHeader: some View {
    VStack(spacing: 8) {
      HStack {
        Status(state: m.paused ? "paused" : m.demo && m.state == "connected" ? "demo" : m.state)
        if !isPhone && !m.demo { Text(m.port).font(.subheadline.weight(.medium)).lineLimit(1) }
        if m.remote && !m.demo && !m.host.isEmpty {
          Text(m.host).font(.caption).foregroundStyle(.secondary).lineLimit(1)
        }
        Spacer(minLength: 4)
        if !isPhone || !m.query.isEmpty {
          Text(m.query.isEmpty ? "Lines" : "Matches").foregroundStyle(.secondary)
        }
        Text(items.count, format: .number).monospacedDigit()
        Picker("View", selection: $mode) {
          ForEach(ConsoleMode.allCases) { mode in Text(mode.title).tag(mode) }
        }.pickerStyle(.menu).fixedSize()
      }
      if showSearch || !m.query.isEmpty {
        HStack {
          Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
          TextField("Search messages", text: $m.query)
            .textFieldStyle(.plain).focused($searchFocused).onSubmit { nextMatch() }
          if !m.query.isEmpty {
            Button {
              m.query = ""
              m.results = []
            } label: {
              Image(systemName: "xmark.circle.fill")
            }
            .buttonStyle(.plain).accessibilityLabel("Clear search").help("Clear search")
          }
        }.padding(.horizontal, 10).padding(.vertical, 7)
          .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
      }
    }.padding()
  }

  private var log: some View {
    ScrollViewReader { reader in
      ScrollView {
        LazyVStack(alignment: .leading, spacing: 0) {
          ForEach(items) { line in
            HStack(alignment: .firstTextBaseline, spacing: 12) {
              if times {
                Text(String((line.localTime ?? String(line.time.dropFirst(11))).prefix(8))).font(
                  .caption.monospaced()
                )
                .foregroundStyle(.secondary)
              }
              Text(mode == .hex ? hexText(line) : displayText(line))
                .font(.system(size: fontSize, design: .monospaced))
                .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
            .padding(.vertical, 4)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contextMenu { lineContextMenu(line) }
            .id(line.id)
          }
        }.padding(.horizontal).padding(.vertical, 8)
      }
      .overlay {
        if items.isEmpty {
          Blank(
            icon: "waveform",
            title: m.query.isEmpty ? "Waiting for messages" : "No matching messages")
        }
      }
      .monitorChange(of: m.lines.last?.id) { id in
        if autoFollow, m.query.isEmpty, let id { reader.scrollTo(id, anchor: .bottom) }
      }
      .monitorChange(of: items.last?.id) { id in
        if autoFollow, let id { reader.scrollTo(id, anchor: .bottom) }
      }
      .monitorChange(of: scrollRevision) { _ in
        if let scrollTarget { reader.scrollTo(scrollTarget, anchor: .bottom) }
      }
    }
  }

  @ViewBuilder private func lineContextMenu(_ line: Line) -> some View {
    Button("Copy Line") { copyText(line.rawText ?? line.text) }
    Button("Copy Entire Buffer") { copyText(items.map(\.text).joined(separator: "\n")) }
      .disabled(items.isEmpty)
    if line.rawText != nil { Button("Copy Raw Line") { copyText(line.rawText ?? line.text) } }
    Divider()
    Button("Clear Display") { clearDisplay() }
    Button("Clear Capture…") { requestClearCapture() }
    if line.id > 0 {
      Button("Delete Lines Above…") { requestDelete(side: "above", line: line) }
      Button("Delete Lines Below…") { requestDelete(side: "below", line: line) }
    }
  }

  private var composer: some View {
    VStack(spacing: 4) {
      HStack(spacing: 8) {
        Button {
          activeSheet = .history
        } label: {
          Label("Command history", systemImage: "clock").labelStyle(.iconOnly)
            #if os(iOS)
              .frame(minWidth: 40, minHeight: 44).contentShape(Rectangle())
            #endif
        }.buttonStyle(.borderless).disabled(m.secret)
        Group {
          if m.secret {
            SecureField("Password", text: $command)
          } else {
            TextField(inputPlaceholder, text: $command)
          }
        }.hostField().textFieldStyle(.roundedBorder).focused($inputFocused).submitLabel(.send).onSubmit(send)
        Menu {
          Picker("Input mode", selection: $inputMode) {
            ForEach(InputMode.allCases) { mode in Text(mode.title).tag(mode) }
          }
          if inputMode == .text {
            Divider()
            Picker("Line ending", selection: $ending) {
              Text("CR").tag("CR")
              Text("LF").tag("LF")
              Text("CRLF").tag("CRLF")
              Text("None").tag("None")
            }
          }
        } label: {
          if inputMode == .text {
            Label(ending, systemImage: "chevron.down")
          } else {
            Label(inputMode.title, systemImage: "chevron.down")
          }
        }.fixedSize()
        Button(action: send) {
          Label("Send", systemImage: "arrow.up.circle.fill").labelStyle(.iconOnly).font(.title2)
            #if os(iOS)
              .frame(minWidth: 44, minHeight: 44).contentShape(Rectangle())
            #endif
        }.buttonStyle(.borderless)
          .disabled(command.isEmpty || m.busy || m.state != "connected")
      }.padding(.horizontal).padding(.top, 10).padding(.bottom, inputError == nil ? 10 : 2)
      if let inputError {
        Text(inputError).font(.caption).foregroundStyle(.red)
          .frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal).padding(.bottom, 8)
      }
    }
  }

  private var inputPlaceholder: LocalizedStringKey {
    switch inputMode {
    case .text: return "Send a command"
    case .hex: return "Hex bytes, for example 0D 0A"
    case .raw: return "Send raw UTF-8 bytes"
    }
  }

  #if os(macOS)
    @ToolbarContentBuilder private var modernToolbar: some CustomizableToolbarContent {
      ToolbarItem(id: "pause", placement: .primaryAction) { pauseButton }
      ToolbarItem(id: "timestamps", placement: .automatic) { timestampButton }
      ToolbarItem(id: "end", placement: .automatic) { bottomButton }
      ToolbarItem(id: "export", placement: .automatic) { exportButton }
      ToolbarItem(id: "search", placement: .automatic) { searchButton }
      ToolbarItem(id: "more", placement: .automatic) { moreMenu }
    }

    @ToolbarContentBuilder private var legacyToolbar: some ToolbarContent {
      ToolbarItem(placement: .primaryAction) { pauseButton }
      ToolbarItem(placement: .automatic) { timestampButton }
      ToolbarItem(placement: .automatic) { bottomButton }
      ToolbarItem(placement: .automatic) { exportButton }
      ToolbarItem(placement: .automatic) { searchButton }
      ToolbarItem(placement: .automatic) { moreMenu }
    }
  #else
    @ToolbarContentBuilder private var mobileToolbar: some ToolbarContent {
      ToolbarItem(placement: .topBarLeading) { pauseButton }
      if isPhone {
        ToolbarItem(placement: .topBarTrailing) {
          ShareLink(item: shareText) { Label("Share messages", systemImage: "square.and.arrow.up") }
            .disabled(items.isEmpty)
        }
        ToolbarItem(placement: .topBarTrailing) { moreMenu }
      } else {
        ToolbarItemGroup(placement: .bottomBar) {
          timestampButton
          bottomButton
          exportButton
          searchButton
          moreMenu
        }
      }
    }
  #endif

  private var pauseButton: some View {
    Button {
      m.paused.toggle()
    } label: {
      Label(m.paused ? "Resume" : "Pause", systemImage: m.paused ? "play" : "pause")
    }.help(m.paused ? "Resume receiving messages" : "Pause the display")
  }

  private var timestampButton: some View {
    Toggle(isOn: $times) { Label("Timestamps", systemImage: "clock") }
      .toggleStyle(.button).help("Show or hide timestamps")
  }

  private var bottomButton: some View {
    Button {
      jumpToBottom()
    } label: {
      Label("Jump to latest", systemImage: "arrow.down.to.line")
    }.help("Jump to the latest message and follow new messages")
  }

  private var exportButton: some View {
    #if os(macOS)
      Button(action: export) { Label("Export…", systemImage: "square.and.arrow.up") }
    #else
      ShareLink(item: shareText) { Label("Share", systemImage: "square.and.arrow.up") }
    #endif
  }

  private var searchButton: some View {
    Button {
      showSearch.toggle()
      if showSearch {
        searchFocused = true
      } else {
        m.query = ""
        m.results = []
      }
    } label: {
      Label("Search", systemImage: "magnifyingglass")
    }
    .help("Search captured messages")
  }

  private var moreMenu: some View {
    Menu {
      Section("Display") {
        Picker("View", selection: $mode) {
          ForEach(ConsoleMode.allCases) { mode in Text(mode.title).tag(mode) }
        }
        Toggle("Show timestamps", isOn: $times)
        Toggle("Follow new messages", isOn: $autoFollow)
        Toggle("Interpret control codes", isOn: $controlCodes)
        Button(showSearch ? "Hide Search" : "Search") {
          showSearch.toggle()
          if showSearch {
            searchFocused = true
          } else {
            m.query = ""
            m.results = []
          }
        }
        Button("Find Next") { nextMatch() }.disabled(m.query.isEmpty || items.isEmpty)
        Button("Clear Search") {
          m.query = ""
          m.results = []
          showSearch = false
        }.disabled(m.query.isEmpty)
        Button("Jump to Latest") { jumpToBottom() }
        Button("Export messages…") { export() }
        Button("Copy Visible Messages") { copyText(shareText) }.disabled(items.isEmpty)
        Button("Clear Display") { clearDisplay() }
        Button("Clear Capture…") { requestClearCapture() }
      }
      Section("Input") {
        Button("Focus Command Field") {
          mode = .lines
          inputFocused = true
        }
        Button("Command History…") { activeSheet = .history }.disabled(m.secret)
        Button("Line Ending…") { showEndingPicker = true }
        Picker("Input Mode", selection: $inputMode) {
          ForEach(InputMode.allCases) { mode in Text(mode.title).tag(mode) }
        }
      }
      Section("Connection and Device") {
        Button(m.state == "connected" ? "Disconnect" : "Reconnect") {
          handle(m.state == "connected" ? "disconnect" : "reconnect")
        }
        Button("Connection Diagnostics…") { activeSheet = .diagnostics }
        Button("Serial Settings…") { activeSheet = .settings }
        Button("Device Controls…") { activeSheet = .signals }.disabled(
          m.demo || m.state != "connected")
        Button("Run Macro…") { activeSheet = .macro }.disabled(m.demo || m.state != "connected")
        Button("Reset Device…") { confirmMacro("reset") }.disabled(m.demo || m.state != "connected")
        Button("Enter Bootloader…") { confirmMacro("enter_bootloader") }.disabled(
          m.demo || m.state != "connected")
        Button("Daemon and REST…") { activeSheet = .daemon }
        Button("Transfer File…") { activeSheet = .transfer }.disabled(
          m.demo || m.state != "connected")
        #if os(macOS)
          Button("Flash Firmware…") { activeSheet = .flash }.disabled(
            m.remote || m.demo || m.state != "connected")
        #endif
      }
      Section {
        Button("Preferences…") { activeSheet = .preferences }
        Button("Close Monitor", role: .destructive) { m.finish() }
      }
    } label: {
      Label("More", systemImage: "ellipsis.circle")
    }.help("More console actions")
  }

  private func handle(_ action: String) {
    switch action {
    case "pause": m.paused.toggle()
    case "export": export()
    case "reconnect": m.action("reconnect")
    case "disconnect": showDisconnect = true
    case "diagnose": activeSheet = .diagnostics
    case "close": m.finish()
    case "timestamps": times.toggle()
    case "end": jumpToBottom()
    case "history": activeSheet = .history
    case "input":
      mode = .lines
      inputFocused = true
    case "ending": showEndingPicker = true
    case "macro": activeSheet = .macro
    case "signals": activeSheet = .signals
    case "reset": confirmMacro("reset")
    case "bootloader": confirmMacro("enter_bootloader")
    case "flash": activeSheet = .flash
    case "transfer": activeSheet = .transfer
    case "settings": activeSheet = .settings
    case "hex": mode = mode == .hex ? .lines : .hex
    case "terminal": mode = mode == .terminal ? .lines : .terminal
    case "raw": mode = mode == .raw ? .lines : .raw
    case "clear": clearDisplay()
    case "erase": requestClearCapture()
    case "controls": controlCodes.toggle()
    case "daemon": activeSheet = .daemon
    case "copy": copyText(items.map { $0.rawText ?? $0.text }.joined(separator: "\n"))
    case "search":
      showSearch = true
      Task {
        await Task.yield()
        searchFocused = true
      }
    case "next": nextMatch()
    case "resetSearch":
      m.query = ""
      m.results = []
      showSearch = false
    case "break": m.action("break")
    default: break
    }
  }

  private func send() {
    guard !command.isEmpty, !m.busy, m.state == "connected" else { return }
    let text = command
    inputError = nil
    m.perform {
      switch inputMode {
      case .text:
        _ = try await m.call(
          "send", ["text": text, "ending": ending, "secret": m.secret ? "1" : "0"])
      case .hex:
        let digits = text.filter { !$0.isWhitespace }
        guard digits.count.isMultiple(of: 2), digits.allSatisfy(\.isHexDigit) else {
          throw BridgeFailure(
            message: String(localized: "Hex input must contain complete byte pairs."))
        }
        _ = try await m.call("write", ["data": text, "isHex": "true"])
      case .raw:
        _ = try await m.call("write", ["data": text, "isHex": "false", "literal": "true"])
      }
      if command == text { command = "" }
      inputFocused = true
    }
  }

  private func displayText(_ line: Line) -> String {
    let raw = line.rawText ?? line.text
    return controlCodes ? interpretedControlText(raw) : visibleControlText(raw)
  }

  private func interpretedControlText(_ text: String) -> String {
    var output: [Character] = []
    var escape = 0
    for scalar in text.unicodeScalars {
      let value = scalar.value
      if escape == 1 {
        if scalar == "[" { escape = 2 } else if scalar == "]" { escape = 3 } else { escape = 0 }
        continue
      }
      if escape == 2 {
        if (0x40...0x7e).contains(value) { escape = 0 }
        continue
      }
      if escape == 3 {
        if value == 0x07 { escape = 0 } else if value == 0x1b { escape = 4 }
        continue
      }
      if escape == 4 {
        escape = 0
        continue
      }
      if value == 0x1b {
        escape = 1
        continue
      }
      if value == 0x9b {
        escape = 2
        continue
      }
      if value == 0x08 {
        if !output.isEmpty { output.removeLast() }
        continue
      }
      if value < 0x20 || value == 0x7f { continue }
      output.append(Character(scalar))
    }
    return String(output)
  }

  private func visibleControlText(_ text: String) -> String {
    text.unicodeScalars.map { scalar in
      let value = scalar.value
      if value == 0x1b { return "\\x1b" }
      if value == 0x9b { return "\\x9b" }
      if value < 0x20 && value != 0x0a && value != 0x0d && value != 0x09 {
        return String(format: "\\x%02x", value)
      }
      if value == 0x7f { return "\\x7f" }
      return String(scalar)
    }.joined()
  }

  private func hexText(_ line: Line) -> String {
    let bytes = Array((line.rawText ?? line.text).utf8)
    return bytes.map { String(format: "%02X", $0) }.joined(separator: " ")
  }

  private func clearDisplay() {
    displayFloorID = m.lines.last?.id ?? displayFloorID
    m.results = []
    m.query = ""
    showSearch = false
  }

  private func requestClearCapture() {
    activeSheet = .clearCapture
    pendingCaptureSummary = nil
    Task {
      do {
        let reply = try await m.call("captureSummary")
        pendingCaptureSummary = (reply.lineCount ?? 0, reply.byteCount ?? 0)
      } catch {
        m.error = error.localizedDescription
        activeSheet = nil
      }
    }
  }

  private func clearCapture(archive: Bool) {
    m.perform {
      _ = try await m.call(
        "captureClear", ["archive": archive ? "true" : "false", "confirmed": "true"])
      m.lines = []
      m.results = []
      m.query = ""
      displayFloorID = 0
      pendingCaptureSummary = nil
    }
  }

  private func requestDelete(side: String, line: Line) {
    let anchor = "\(line.time) \(line.text)"
    let through = side == "below" ? m.lines.last?.id : nil
    pendingDelete = DeleteTarget(
      side: side, lineID: line.id, through: through, anchor: anchor, count: 0)
    activeSheet = .deleteLines
    Task {
      do {
        var fields: Fields = [
          "side": side, "lineId": String(line.id), "dryRun": "true",
          "archive": "true", "confirmed": "true",
        ]
        if let through { fields["through"] = String(through) }
        let reply = try await m.call("captureDelete", fields)
        pendingDelete = DeleteTarget(
          side: side, lineID: line.id, through: through, anchor: anchor, count: reply.lineCount ?? 0
        )
      } catch {
        m.error = error.localizedDescription
        activeSheet = nil
      }
    }
  }

  private func deleteLines(_ target: DeleteTarget, archive: Bool) {
    m.perform {
      var fields: Fields = [
        "side": target.side, "lineId": String(target.lineID), "dryRun": "false",
        "archive": archive ? "true" : "false", "confirmed": "true",
      ]
      if let through = target.through { fields["through"] = String(through) }
      _ = try await m.call("captureDelete", fields)
      if target.side == "above" {
        m.lines.removeAll { $0.id < target.lineID }
        m.results.removeAll { $0.id < target.lineID }
      } else {
        let through = target.through
        m.lines.removeAll { line in
          line.id > target.lineID && (through.map { line.id <= $0 } ?? true)
        }
        m.results.removeAll { line in
          line.id > target.lineID && (through.map { line.id <= $0 } ?? true)
        }
      }
      pendingDelete = nil
    }
  }

  private func confirmMacro(_ name: String) {
    pendingMacro = name
    showMacroConfirmation = true
  }

  private func jumpToBottom() {
    autoFollow = true
    if let id = items.last?.id ?? m.lines.last?.id {
      scrollTarget = id
      scrollRevision += 1
    }
  }

  private func nextMatch() {
    guard !items.isEmpty else { return }
    let next = items.first(where: { $0.id > (scrollTarget ?? 0) }) ?? items[0]
    scrollTarget = next.id
    scrollRevision += 1
  }

  private func export() { activeSheet = .exportCapture }
}

private struct CaptureExport: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  let visible: String
  @State private var format = "txt"
  @State private var first = ""
  @State private var last = ""
  @State private var failure: String?
  @State private var working = false
  @State private var file: URL?
  @State private var folder = FileManager.default.temporaryDirectory.appendingPathComponent(
    UUID().uuidString)
  var body: some View {
    VStack(alignment: .leading, spacing: 16) {
      Text("Export messages…").font(.title2.bold())
      Text("Check the selection for sensitive data before sharing.")
      Button("Copy Visible Messages") {
        copyText(visible)
        dismiss()
      }.disabled(visible.isEmpty)
      Divider()
      Text("Recorded lines").font(.headline)
      Text("Leave both fields empty to export the entire capture, including hidden lines.")
        .foregroundStyle(.secondary)
      HStack {
        TextField("First line ID", text: $first).hostField()
        TextField("Last line ID", text: $last).hostField()
      }.textFieldStyle(.roundedBorder)
      Picker("Format", selection: $format) {
        ForEach(["txt", "csv", "jsonl"], id: \.self) { Text(verbatim: $0.uppercased()).tag($0) }
      }.pickerStyle(.segmented)
      if let failure { Notice(reason: failure) }
      HStack {
        Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
        Spacer()
        if working { ProgressView().controlSize(.small) }
        #if os(iOS)
          if let file {
            ShareLink(item: file) { Label("Share…", systemImage: "square.and.arrow.up") }
          }
        #endif
        Button("Export…") { save() }.buttonStyle(.borderedProminent)
      }
    }.formScreen().disabled(working).interactiveDismissDisabled(working)
      .monitorChange(of: [format, first, last]) { _ in
        file = nil
        failure = nil
      }
      .onDisappear {
        #if os(iOS)
          try? FileManager.default.removeItem(at: folder)
        #endif
      }
  }
  private func save() {
    guard let start = Int64(first.isEmpty ? "1" : first),
      let end = Int64(last.isEmpty ? String(Int64.max) : last), start > 0, end >= start
    else {
      failure = String(localized: "Enter positive line numbers in ascending order.")
      return
    }
    let name = "devserial." + format
    #if os(macOS)
      let panel = NSSavePanel()
      panel.nameFieldStringValue = name
      guard panel.runModal() == .OK, let url = panel.url else { return }
    #else
      let url = folder.appendingPathComponent(name)
    #endif
    failure = nil
    working = true
    file = nil
    Task {
      defer { working = false }
      do {
        #if os(iOS)
          try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        #endif
        _ = try await m.call(
          "export",
          ["format": format, "start": String(start), "end": String(end), "path": url.path])
        #if os(iOS)
          file = url
        #else
          dismiss()
        #endif
      } catch { failure = error.localizedDescription }
    }
  }
}
