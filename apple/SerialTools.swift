// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
import SwiftUI

struct TerminalCursor: Decodable {
  let row: Int
  let col: Int
  let visible: Bool
}

struct TerminalClient: Decodable {
  let id: String
  let kind: String
}

struct TerminalKeyboard: Decodable {
  let client: TerminalClient
  let idleMs: Int?
  let expiresInMs: Int?
}

struct TerminalScreen: Decodable {
  let rows: Int
  let cols: Int
  let cursor: TerminalCursor
  let lines: [String]
  let history: [String]?
  let historyLen: Int?
  let generation: Int64
  let quietMs: Int?
  let alternateScreen: Bool?
  let applicationCursor: Bool?
  let title: String?
  let keyboard: TerminalKeyboard?
}

struct ByteChunk: Decodable, Identifiable {
  let id: Int64
  let time: String
  let hex: String
}

private func encodeTerminalInput(_ values: [Any]) -> String {
  guard JSONSerialization.isValidJSONObject(values),
    let data = try? JSONSerialization.data(withJSONObject: values),
    let encoded = String(data: data, encoding: .utf8)
  else { return "[]" }
  return encoded
}

private func decodeHex(_ text: String) -> [UInt8] {
  let digits = text.filter { !$0.isWhitespace }
  guard digits.count.isMultiple(of: 2) else { return [] }
  var bytes: [UInt8] = []
  var index = digits.startIndex
  while index < digits.endIndex {
    let end = digits.index(index, offsetBy: 2)
    guard let byte = UInt8(digits[index..<end], radix: 16) else { return [] }
    bytes.append(byte)
    index = end
  }
  return bytes
}

private func hexRows(_ bytes: [UInt8]) -> [String] {
  var output: [String] = []
  var start = 0
  while start < bytes.count {
    let row = Array(bytes[start..<min(start + 16, bytes.count)])
    let hex = row.enumerated().map { index, byte in
      "\(index == 8 ? " " : "") \(String(format: "%02x", byte))"
    }.joined()
    let padding =
      String(repeating: "   ", count: 16 - row.count)
      + (row.count <= 8 ? " " : "")
    let ascii = String(
      row.map { byte in
        byte >= 0x20 && byte <= 0x7e ? Character(UnicodeScalar(byte)) : "."
      })
    output.append(String(format: "%08x", start) + " " + hex + padding + "  |" + ascii + "|")
    start += 16
  }
  return output
}

struct TerminalPane: View {
  @EnvironmentObject private var m: Monitor
  @AppStorage("monitor.fontSize") private var fontSize = 13.0
  @State private var screen: TerminalScreen?
  @State private var input = ""
  @State private var message: String?
  @State private var confirmingTake = false
  @FocusState private var inputFocused: Bool

  private var ownClientID: String { "gui-\(ProcessInfo.processInfo.processIdentifier)" }
  private var heldByOther: Bool {
    guard let holder = screen?.keyboard else { return false }
    return holder.client.id != ownClientID
  }

  var body: some View {
    VStack(spacing: 0) {
      HStack(spacing: 10) {
        Label("Terminal", systemImage: "terminal")
          .font(.headline)
        if let screen {
          Text("\(screen.cols) × \(screen.rows)").monospacedDigit().foregroundStyle(.secondary)
          if let title = screen.title, !title.isEmpty {
            Text(title).lineLimit(1).foregroundStyle(.secondary)
          }
        }
        Spacer()
        if heldByOther {
          Label("Keyboard in use", systemImage: "keyboard.badge.ellipsis")
            .foregroundStyle(.orange)
          Button("Take over…") { confirmingTake = true }
        } else if screen?.keyboard != nil {
          Label("Keyboard held here", systemImage: "keyboard")
            .foregroundStyle(.secondary)
          Button("Release") { releaseKeyboard() }
        } else {
          Label("Keyboard available", systemImage: "keyboard")
            .foregroundStyle(.secondary)
        }
      }.padding(.horizontal).padding(.vertical, 9)

      Divider()
      ScrollViewReader { reader in
        ScrollView([.vertical, .horizontal]) {
          VStack(alignment: .leading, spacing: 0) {
            ForEach(Array((screen?.history ?? []).enumerated()), id: \.offset) { _, line in
              Text(line.isEmpty ? " " : line)
                .font(.system(size: fontSize, design: .monospaced))
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            if screen?.history?.isEmpty == false {
              Divider().padding(.vertical, 4)
            }
            ForEach(Array((screen?.lines ?? []).enumerated()), id: \.offset) { index, line in
              terminalLine(line, row: index, cursor: screen?.cursor)
                .id(index)
            }
          }.padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        #if os(macOS)
          .background(Color(nsColor: .textBackgroundColor))
        #else
          .background(Color(uiColor: .secondarySystemBackground))
        #endif
        .onAppear {
          if let last = screen?.lines.indices.last { reader.scrollTo(last, anchor: .bottom) }
        }
        .monitorChange(of: screen?.generation) { _ in
          if let last = screen?.lines.indices.last { reader.scrollTo(last, anchor: .bottom) }
        }
      }

      if let message {
        Text(message).font(.callout).foregroundStyle(.secondary)
          .frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal).padding(.top, 6)
      }
      Divider()
      HStack(spacing: 8) {
        TextField(
          heldByOther ? "Keyboard is held by another client" : "Type into the device terminal",
          text: $input
        )
        .hostField().textFieldStyle(.roundedBorder).focused($inputFocused)
        .disabled(heldByOther || m.state != "connected")
        .onSubmit { sendTextAndEnter() }
        Button("Send") { sendTextAndEnter() }
          .disabled(heldByOther || m.state != "connected")
        Menu {
          ForEach(
            [
              "Enter", "Tab", "Backspace", "Escape", "Up", "Down", "Left", "Right", "PageUp",
              "PageDown", "Ctrl+C",
            ], id: \.self
          ) { key in
            Button(key) { sendKey(key) }
          }
        } label: {
          Label("Keys", systemImage: "keyboard").labelStyle(.iconOnly)
        }.disabled(heldByOther || m.state != "connected")
      }.padding()
    }
    .background(.background)
    .task(id: m.session) {
      while !Task.isCancelled && !m.session.isEmpty {
        do {
          var fields: Fields = ["styles": "false", "history": "80"]
          if let screen {
            fields["afterGeneration"] = String(screen.generation)
            fields["waitMs"] = "500"
          }
          let reply = try await m.call("termScreen", fields)
          if let latest = reply.screen { screen = latest }
          message = nil
        } catch {
          if !Task.isCancelled { message = error.localizedDescription }
        }
        try? await Task.sleep(nanoseconds: 350_000_000)
      }
    }
    .onDisappear { Task { _ = try? await m.call("termRelease") } }
    .confirmationDialog(
      "Take the terminal keyboard?", isPresented: $confirmingTake, titleVisibility: .visible
    ) {
      Button("Take keyboard", role: .destructive) { takeKeyboard() }
      Button("Cancel", role: .cancel) {}
    } message: {
      Text(
        "Another client currently holds the keyboard. Taking it interrupts that client’s terminal input."
      )
    }
  }

  @ViewBuilder private func terminalLine(_ line: String, row: Int, cursor: TerminalCursor?)
    -> some View
  {
    if let cursor, cursor.visible, cursor.row == row {
      let chars = Array(line)
      let col = min(max(cursor.col, 0), chars.count)
      HStack(spacing: 0) {
        Text(String(chars.prefix(col)))
        Text("▏").foregroundStyle(.tint)
        Text(String(chars.dropFirst(col)))
      }
      .font(.system(size: fontSize, design: .monospaced))
      .textSelection(.enabled)
      .frame(maxWidth: .infinity, alignment: .leading)
    } else {
      Text(line.isEmpty ? " " : line)
        .font(.system(size: fontSize, design: .monospaced))
        .textSelection(.enabled)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
  }

  private func sendTextAndEnter() {
    var values: [Any] = []
    if !input.isEmpty { values.append(input) }
    values.append(["key": "Enter"])
    send(values)
    input = ""
    inputFocused = true
  }

  private func sendKey(_ key: String) {
    send([["key": key]])
    inputFocused = true
  }

  private func send(_ values: [Any], take: Bool = false) {
    let encoded = encodeTerminalInput(values)
    Task {
      do {
        var fields: Fields = ["input": encoded]
        if take { fields["take"] = "true" }
        let reply = try await m.call("termKeys", fields)
        if let keyboard = reply.keyboard {
          message =
            String(localized: "Keyboard in use")
            + " · \(keyboard.client.kind) (\(keyboard.client.id))"
        } else {
          message = nil
        }
      } catch {
        message = error.localizedDescription
      }
    }
  }

  private func takeKeyboard() {
    send([], take: true)
  }

  private func releaseKeyboard() {
    Task {
      do {
        let reply = try await m.call("termRelease")
        message =
          reply.released == true
          ? String(localized: "Keyboard released.")
          : String(localized: "This window did not hold the keyboard.")
      } catch {
        message = error.localizedDescription
      }
    }
  }
}

struct RawBytesPane: View {
  @EnvironmentObject private var m: Monitor
  @AppStorage("monitor.fontSize") private var fontSize = 13.0
  @State private var chunks: [ByteChunk] = []
  @State private var nextAfterID: Int64?
  @State private var message: String?
  @State private var generation = 0

  var body: some View {
    VStack(spacing: 0) {
      HStack {
        Label("Raw bytes", systemImage: "waveform.path.ecg").font(.headline)
        Spacer()
        Text("\(chunks.count) chunks").foregroundStyle(.secondary).monospacedDigit()
        Button {
          generation += 1
        } label: {
          Label("Refresh", systemImage: "arrow.clockwise")
        }
      }.padding(.horizontal).padding(.vertical, 9)
      Divider()
      ScrollViewReader { reader in
        ScrollView {
          LazyVStack(alignment: .leading, spacing: 8) {
            ForEach(chunks) { chunk in
              VStack(alignment: .leading, spacing: 3) {
                Text(chunk.time).font(.caption.monospaced()).foregroundStyle(.secondary)
                ForEach(hexRows(decodeHex(chunk.hex)), id: \.self) { line in
                  Text(line).font(.system(size: fontSize, design: .monospaced)).textSelection(
                    .enabled)
                }
              }.padding(.vertical, 4).frame(maxWidth: .infinity, alignment: .leading)
                .contextMenu { Button("Copy Hex") { copyText(chunk.hex) } }
                .id(chunk.id)
            }
          }.padding(.horizontal).padding(.vertical, 8)
        }
        .monitorChange(of: chunks.last?.id) { id in
          if UserDefaults.standard.object(forKey: "monitor.autoFollow") as? Bool ?? true, let id {
            reader.scrollTo(id, anchor: .bottom)
          }
        }
        .overlay {
          if chunks.isEmpty { Blank(icon: "waveform.path.ecg", title: "No raw bytes captured") }
        }
      }
      if let message {
        Text(message).font(.callout).foregroundStyle(.secondary)
          .frame(maxWidth: .infinity, alignment: .leading).padding()
      }
    }
    .task(id: "\(m.session)-\(generation)") {
      do {
        var first = try await m.call("readBytes", ["tailBytes": "8192", "limitBytes": "8192"])
        chunks = first.chunks ?? []
        nextAfterID = first.nextAfterId
        message = nil
        while !Task.isCancelled && !m.session.isEmpty {
          var fields: Fields = ["limitBytes": "8192", "waitMs": "500"]
          if let nextAfterID { fields["after"] = String(nextAfterID) }
          first = try await m.call("readBytes", fields)
          let newChunks = first.chunks ?? []
          if !newChunks.isEmpty { chunks.append(contentsOf: newChunks) }
          nextAfterID = first.nextAfterId ?? newChunks.last?.id ?? nextAfterID
          if chunks.count > 400 { chunks.removeFirst(chunks.count - 400) }
          message = nil
          try await Task.sleep(nanoseconds: 350_000_000)
        }
      } catch {
        if !Task.isCancelled { message = error.localizedDescription }
      }
    }
  }
}

private struct SerialConfiguration {
  var baud = "115200"
  var dataBits = "8"
  var stopBits = "1"
  var parity = "none"
  var flow = "none"
}

struct SerialSettingsPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  @State private var settings = SerialConfiguration()
  @State private var loading = true
  @State private var working = false
  @State private var message: String?

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Serial settings").font(.title2.bold())
      Text("These values are applied to the active port through its devserial daemon.")
        .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      HStack {
        Text("Baud rate")
        Spacer()
        TextField("Baud rate", text: $settings.baud).hostField().frame(width: 120)
        Menu("Common rates") {
          ForEach(
            ["9600", "19200", "38400", "57600", "115200", "230400", "460800", "921600"], id: \.self
          ) { rate in
            Button(rate) { settings.baud = rate }
          }
        }
      }
      Picker("Data bits", selection: $settings.dataBits) {
        ForEach(["5", "6", "7", "8"], id: \.self) { Text($0).tag($0) }
      }
      Picker("Stop bits", selection: $settings.stopBits) {
        ForEach(["1", "2"], id: \.self) { Text($0).tag($0) }
      }
      Picker("Parity", selection: $settings.parity) {
        Text(String(localized: "None")).tag("none")
        Text("Even").tag("even")
        Text("Odd").tag("odd")
      }
      Picker("Flow control", selection: $settings.flow) {
        Text(String(localized: "None")).tag("none")
        Text("Hardware").tag("hardware")
        Text("Software").tag("software")
      }
      if let message { Text(message).font(.callout).foregroundStyle(.secondary) }
      HStack {
        if loading || working { ProgressView().controlSize(.small) }
        Spacer()
        Button("Cancel") { dismiss() }
        Button("Apply") { save() }.buttonStyle(.borderedProminent).disabled(
          loading || working || UInt32(settings.baud) == nil)
      }
    }
    .formScreen()
    .task {
      do {
        let reply = try await m.call("settingsGet")
        settings.baud = reply.baud ?? settings.baud
        settings.dataBits = reply.dataBits ?? settings.dataBits
        settings.stopBits = reply.stopBits ?? settings.stopBits
        settings.parity = reply.parity ?? settings.parity
        settings.flow = reply.flow ?? settings.flow
        message = reply.summary
      } catch { message = error.localizedDescription }
      loading = false
    }
  }

  private func save() {
    working = true
    Task {
      do {
        let reply = try await m.call(
          "settingsSet",
          [
            "baud": settings.baud, "dataBits": settings.dataBits, "stopBits": settings.stopBits,
            "parity": settings.parity, "flow": settings.flow,
          ])
        message = reply.summary ?? String(localized: "Serial settings applied.")
        working = false
        dismiss()
      } catch {
        message = error.localizedDescription
        working = false
      }
    }
  }
}

struct HistoryPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  let select: (String) -> Void
  @State private var entries: [String] = []
  @State private var query = ""
  @State private var loading = true
  @State private var clearing = false
  @State private var message: String?
  @State private var confirmClear = false

  private var filtered: [String] {
    guard !query.isEmpty else { return entries }
    return entries.filter { $0.localizedCaseInsensitiveContains(query) }
  }

  var body: some View {
    VStack(spacing: 0) {
      HStack {
        Text("Command history").font(.title2.bold())
        Spacer()
        Button("Clear History…") { confirmClear = true }.disabled(entries.isEmpty || clearing)
        Button("Done") { dismiss() }
      }.padding()
      TextField("Search sent commands", text: $query).hostField().textFieldStyle(.roundedBorder)
        .padding(.horizontal)
      if let message {
        Text(message).font(.callout).foregroundStyle(.secondary).padding(.horizontal).padding(
          .top, 8)
      }
      List {
        ForEach(Array(filtered.enumerated()), id: \.offset) { _, command in
          HStack {
            Button {
              select(command)
              dismiss()
            } label: {
              Text(command).font(.body.monospaced()).frame(maxWidth: .infinity, alignment: .leading)
            }.buttonStyle(.plain)
            Button(role: .destructive) {
              delete(command)
            } label: {
              Image(systemName: "trash").labelStyle(.iconOnly)
            }.buttonStyle(.borderless).help("Delete from history")
          }.contextMenu {
            Button("Use Command") {
              select(command)
              dismiss()
            }
            Button("Delete from History", role: .destructive) { delete(command) }
          }
        }
      }
      .overlay {
        if loading {
          ProgressView("Loading history…")
        } else if entries.isEmpty {
          Blank(icon: "clock", title: "No previous commands")
        } else if filtered.isEmpty {
          Blank(icon: "magnifyingglass", title: "No matching commands")
        }
      }
    }
    .frame(minWidth: 420, minHeight: 360)
    .task { await load() }
    .confirmationDialog(
      "Delete the entire command history?", isPresented: $confirmClear, titleVisibility: .visible
    ) {
      Button("Delete History", role: .destructive) { clear() }
      Button("Cancel", role: .cancel) {}
    } message: {
      Text("This removes every saved command for this port. It does not change the capture.")
    }
  }

  private func load() async {
    do { entries = Array((try await m.call("history").history ?? []).reversed()) } catch {
      message = error.localizedDescription
    }
    loading = false
  }

  private func delete(_ command: String) {
    Task {
      do {
        _ = try await m.call("historyDelete", ["command": command, "confirmed": "true"])
        entries.removeAll { $0 == command }
      } catch { message = error.localizedDescription }
    }
  }

  private func clear() {
    clearing = true
    Task {
      do {
        _ = try await m.call("historyClear", ["confirmed": "true"])
        entries = []
        message = String(localized: "Command history deleted.")
      } catch { message = error.localizedDescription }
      clearing = false
    }
  }
}

struct DaemonLifecycle: Decodable {
  let idleSeconds: Int64
  let source: String
  let stopsInSeconds: Int64?
  let leases: [String]
}

struct DaemonPortInfo: Decodable, Identifiable {
  let name: String
  let totalLines: Int64
  var id: String { name }
}

struct RestStateInfo: Decodable {
  let listening: Bool
  let bind: String
  let port: Int
  let reason: String?
  let tokenRequired: Bool
  let tls: Bool
}

struct TransferPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  @State private var direction = "send"
  @State private var path = ""
  @State private var protocolName = "zmodem"
  @State private var working = false
  @State private var result: String?

  private let protocols = [
    ("zmodem", "ZMODEM"), ("ymodem", "YMODEM"), ("xmodem-1k", "XMODEM-1K"),
    ("xmodem-crc", "XMODEM-CRC"), ("xmodem", "XMODEM"),
  ]

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("File transfer").font(.title2.bold())
      Text(
        "Transfer files over the serial port using a modem protocol. The path is read or written by the daemon."
      )
      .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      #if os(macOS)
        if m.remote {
          Label("The file path is on the remote host.", systemImage: "network")
            .font(.callout).foregroundStyle(.orange)
        }
      #endif
      Picker("Direction", selection: $direction) {
        Text("Send file").tag("send")
        Text("Receive file").tag("receive")
      }.pickerStyle(.segmented)
      Picker("Protocol", selection: $protocolName) {
        ForEach(protocols, id: \.0) { Text($0.1).tag($0.0) }
      }
      HStack {
        TextField(
          direction == "send" ? "Path to file to send" : "Directory to receive into", text: $path
        )
        .hostField().textFieldStyle(.roundedBorder)
        #if os(macOS)
          if !m.remote {
            Button("Browse…") { choosePath() }
          }
        #endif
      }
      if let result {
        Text(result).font(.callout.monospaced()).textSelection(.enabled)
          .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      }
      HStack {
        if working { ProgressView().controlSize(.small) }
        Spacer()
        Button("Close") { dismiss() }
        Button(direction == "send" ? "Send File" : "Receive File") { startTransfer() }
          .buttonStyle(.borderedProminent).disabled(
            working
              || (direction == "send"
                && path.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
          )
      }
    }.formScreen()
  }

  private func startTransfer() {
    let targetPath = path.trimmingCharacters(in: .whitespacesAndNewlines)
    working = true
    result =
      direction == "send"
      ? String(localized: "Waiting for the receiver…")
      : String(localized: "Waiting for the sender…")
    Task {
      do {
        let reply = try await m.call(
          "transfer",
          [
            "direction": direction, "path": targetPath.isEmpty ? "." : targetPath,
            "protocol": protocolName,
          ])
        result = reply.result ?? String(localized: "Transfer finished.")
      } catch {
        result = error.localizedDescription
      }
      working = false
    }
  }

  #if os(macOS)
    private func choosePath() {
      let panel = direction == "send" ? NSOpenPanel() : NSOpenPanel()
      panel.canChooseFiles = direction == "send"
      panel.canChooseDirectories = direction == "receive"
      panel.allowsMultipleSelection = false
      panel.prompt =
        direction == "send" ? String(localized: "Choose File") : String(localized: "Choose Folder")
      if panel.runModal() == .OK, let url = panel.url { path = url.path }
    }
  #endif
}

private enum ESPAction {
  case information
  case flash
  case erase
  case read
}

struct FlashPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  @State private var path = ""
  @State private var baud = ""
  @State private var reset = "auto"
  @State private var bootloader = ""
  @State private var partitionTable = ""
  @State private var partitionTableOffset = ""
  @State private var targetAppPartition = ""
  @State private var flashSize = ""
  @State private var flashMode = ""
  @State private var flashFrequency = ""
  @State private var address = ""
  @State private var length = ""
  @State private var backupPath = ""
  @State private var showReadBackup = false
  @State private var advanced = false
  @State private var working = false
  @State private var pendingAction: ESPAction?
  @State private var confirmAction = false
  @State private var result: String?

  var body: some View {
    VStack(alignment: .leading, spacing: 12) {
      Text("ESP firmware").font(.title2.bold())
      Text(
        "Flash and erase reset the chip. Flash writes the selected ELF image. Erase removes all firmware and data."
      )
      .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      HStack {
        TextField("Firmware image (.elf)", text: $path).hostField().textFieldStyle(.roundedBorder)
        #if os(macOS)
          if !m.remote { Button("Browse…") { chooseImage() } }
        #endif
      }
      HStack {
        TextField("Flashing baud rate (optional)", text: $baud).hostField()
        Picker("Reset", selection: $reset) {
          Text("Automatic").tag("auto")
          Text("USB reset").tag("usb-reset")
          Text("No reset").tag("no-reset")
          Text("No reset or sync").tag("no-reset-no-sync")
        }
      }
      DisclosureGroup("Flash layout", isExpanded: $advanced) {
        Group {
          TextField("Bootloader path (optional)", text: $bootloader).hostField()
          TextField("Partition table path (optional)", text: $partitionTable).hostField()
          TextField("Partition table offset (optional)", text: $partitionTableOffset).hostField()
          TextField("Target application partition (optional)", text: $targetAppPartition)
            .hostField()
          HStack {
            TextField("Flash size", text: $flashSize).hostField()
            TextField("Flash mode", text: $flashMode).hostField()
            TextField("Flash frequency", text: $flashFrequency).hostField()
          }
        }.textFieldStyle(.roundedBorder)
      }
      DisclosureGroup("Read flash backup", isExpanded: $showReadBackup) {
        Text("Reading flash restarts the device after the backup. Choose a new output file path.")
          .font(.callout).foregroundStyle(.secondary)
        TextField("Backup file path", text: $backupPath).hostField().textFieldStyle(.roundedBorder)
        HStack {
          TextField("Address (optional)", text: $address).hostField()
          TextField("Length (optional)", text: $length).hostField()
        }.textFieldStyle(.roundedBorder)
        Button("Read Flash to File…") { ask(.read) }.disabled(
          working || backupPath.isEmpty || m.state != "connected")
      }
      if let result {
        ScrollView {
          Text(result).font(.callout.monospaced()).textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
        }.frame(maxHeight: 140).padding(8).background(
          .quaternary, in: RoundedRectangle(cornerRadius: 8))
      }
      HStack {
        if working { ProgressView().controlSize(.small) }
        Spacer()
        Button("Close") { dismiss() }
        Button("Chip Info…") { ask(.information) }.disabled(working || m.state != "connected")
        Button("Erase Flash…", role: .destructive) { ask(.erase) }.disabled(
          working || m.state != "connected")
        Button("Flash…") { ask(.flash) }.buttonStyle(.borderedProminent)
          .disabled(
            working || m.state != "connected"
              || path.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
      }
    }
    .formScreen()
    .confirmationDialog(confirmationTitle, isPresented: $confirmAction, titleVisibility: .visible) {
      Button(confirmationButton, role: .destructive) { if let pendingAction { run(pendingAction) } }
      Button("Cancel", role: .cancel) { pendingAction = nil }
    } message: {
      Text(confirmationMessage)
    }
  }

  private var confirmationTitle: LocalizedStringKey {
    switch pendingAction {
    case .information: return "Read ESP chip information?"
    case .flash: return "Flash this ESP device?"
    case .erase: return "Erase the entire ESP flash?"
    case .read: return "Read a flash backup?"
    case nil: return "Continue?"
    }
  }

  private var confirmationButton: LocalizedStringKey {
    switch pendingAction {
    case .information: return "Read Information"
    case .flash: return "Flash Firmware"
    case .erase: return "Erase Flash"
    case .read: return "Read Flash"
    case nil: return "Continue"
    }
  }

  private var confirmationMessage: LocalizedStringKey {
    switch pendingAction {
    case .information: return "The chip resets after this query and its application starts again."
    case .flash:
      return
        "This replaces firmware on the chip and resets it. Verify the image and flash layout before continuing."
    case .erase:
      return "This permanently erases the entire flash, including firmware and stored data."
    case .read:
      return
        "The chip resets after the backup. The output path must be new and writable by the daemon."
    case nil: return ""
    }
  }

  private func ask(_ action: ESPAction) {
    pendingAction = action
    confirmAction = true
  }

  private func run(_ action: ESPAction) {
    pendingAction = nil
    working = true
    Task {
      do {
        let reply: Reply
        switch action {
        case .information:
          reply = try await m.call("espInfo", ["reset": reset, "confirmed": "true"])
        case .flash:
          var fields: Fields = ["path": path, "reset": reset, "confirmed": "true"]
          if !baud.isEmpty { fields["baud"] = baud }
          if !bootloader.isEmpty { fields["bootloader"] = bootloader }
          if !partitionTable.isEmpty { fields["partitionTable"] = partitionTable }
          if !partitionTableOffset.isEmpty { fields["partitionTableOffset"] = partitionTableOffset }
          if !targetAppPartition.isEmpty { fields["targetAppPartition"] = targetAppPartition }
          if !flashSize.isEmpty { fields["flashSize"] = flashSize }
          if !flashMode.isEmpty { fields["flashMode"] = flashMode }
          if !flashFrequency.isEmpty { fields["flashFrequency"] = flashFrequency }
          reply = try await m.call("espFlash", fields)
        case .erase:
          reply = try await m.call("espErase", ["reset": reset, "confirmed": "true"])
        case .read:
          var fields: Fields = ["path": backupPath, "reset": reset, "confirmed": "true"]
          if !address.isEmpty { fields["address"] = address }
          if !length.isEmpty { fields["length"] = length }
          if !baud.isEmpty { fields["baud"] = baud }
          reply = try await m.call("espReadFlash", fields)
        }
        result = reply.result ?? String(localized: "Operation finished.")
      } catch {
        result = error.localizedDescription
      }
      working = false
    }
  }

  #if os(macOS)
    private func chooseImage() {
      let panel = NSOpenPanel()
      panel.canChooseFiles = true
      panel.canChooseDirectories = false
      panel.allowsMultipleSelection = false
      panel.prompt = String(localized: "Choose Firmware")
      if panel.runModal() == .OK, let url = panel.url { path = url.path }
    }
  #endif
}

struct SignalsPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  @State private var message: String?
  @State private var pendingMacro: String?
  @State private var confirmMacro = false
  @State private var busy = false

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Device controls").font(.title2.bold())
      Text(
        "These controls affect the serial device. Reset and bootloader actions may interrupt its current work."
      )
      .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      HStack {
        Button("Set DTR") { signal(["dtr": "true"]) }
        Button("Clear DTR") { signal(["dtr": "false"]) }
      }
      HStack {
        Button("Set RTS") { signal(["rts": "true"]) }
        Button("Clear RTS") { signal(["rts": "false"]) }
        Button("Send Break") { action("break") }
      }
      HStack {
        Button("Reset…") { askMacro("reset") }
        Button("Bootloader…") { askMacro("enter_bootloader") }
        Button("USB Bootloader…") { askMacro("enter_usb_bootloader") }
      }
      if let message { Text(message).font(.callout).foregroundStyle(.secondary) }
      HStack {
        if busy { ProgressView().controlSize(.small) }
        Spacer()
        Button("Close") { dismiss() }
      }
    }
    .formScreen()
    .confirmationDialog("Run device action?", isPresented: $confirmMacro, titleVisibility: .visible)
    {
      Button(pendingMacro == "reset" ? "Reset Device" : "Enter Bootloader", role: .destructive) {
        if let pendingMacro { action("macro", ["name": pendingMacro]) }
      }
      Button("Cancel", role: .cancel) { pendingMacro = nil }
    } message: {
      Text("This changes the device state and can interrupt its current operation.")
    }
  }

  private func askMacro(_ name: String) {
    pendingMacro = name
    confirmMacro = true
  }

  private func signal(_ fields: Fields) { action("signal", fields) }

  private func action(_ op: String, _ fields: Fields = [:]) {
    busy = true
    Task {
      do {
        _ = try await m.call(op, fields)
        message = String(localized: "Device command sent.")
      } catch { message = error.localizedDescription }
      busy = false
    }
  }
}

struct MacroPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  @State private var name = ""
  @State private var message: String?
  @State private var working = false

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Run device macro").font(.title2.bold())
      Text("Enter a macro name configured for this port, such as reset or enter_bootloader.")
        .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      TextField("Macro name", text: $name).hostField()
      if let message { Text(message).foregroundStyle(.secondary) }
      HStack {
        if working { ProgressView().controlSize(.small) }
        Spacer()
        Button("Cancel") { dismiss() }
        Button("Run Macro") { run() }.buttonStyle(.borderedProminent).disabled(
          name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || working)
      }
    }.formScreen()
  }

  private func run() {
    working = true
    Task {
      do {
        _ = try await m.call(
          "macro", ["name": name.trimmingCharacters(in: .whitespacesAndNewlines)])
        dismiss()
      } catch { message = error.localizedDescription }
      working = false
    }
  }
}

struct DiagnosticsPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  @State private var diagnostic: String?
  @State private var working = false

  private var report: String {
    [
      "Port: \(m.port)",
      "Connection: \(m.state)",
      "Remote host: \(m.remote ? m.host : "This Mac")",
      "Session: \(m.session)",
      m.detail.isEmpty ? nil : "Detail: \(m.detail)",
      m.error.map { "Error: \($0)" },
      diagnostic,
    ].compactMap { $0 }.joined(separator: "\n")
  }

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Connection diagnostics").font(.title2.bold())
      Text(report).font(.body.monospaced()).textSelection(.enabled)
      HStack {
        Button("Copy Report") { copyText(report) }
        Spacer()
        if working { ProgressView().controlSize(.small) }
        Button("Run Diagnostics") { runDiagnostics() }.disabled(working)
        if m.state != "connected" { Button("Reconnect") { m.action("reconnect") } }
        Button("Done") { dismiss() }
      }
    }.formScreen()
  }

  private func runDiagnostics() {
    working = true
    Task {
      do {
        let reply = try await m.call("diagnose", ["error": m.error ?? m.detail])
        diagnostic =
          reply.result ?? reply.detail
          ?? String(localized: "No additional diagnostics were returned.")
      } catch {
        diagnostic = error.localizedDescription
      }
      working = false
    }
  }
}

struct DaemonPane: View {
  @EnvironmentObject private var m: Monitor
  @Environment(\.dismiss) private var dismiss
  @State private var idleSeconds = "300"
  @State private var lifecycle: DaemonLifecycle?
  @State private var ports: [DaemonPortInfo] = []
  @State private var restURL: String?
  @State private var restState: RestStateInfo?
  @State private var message: String?
  @State private var loading = true
  @State private var working = false
  @State private var restBind = ""
  @State private var restPort = ""
  @State private var restToken = ""
  @State private var pendingStop = false
  @State private var pendingRESTStart = false
  @State private var pendingRESTStop = false

  var body: some View {
    VStack(alignment: .leading, spacing: 12) {
      Text("Daemon").font(.title2.bold())
      Text("The daemon keeps the serial capture running for connected clients.")
        .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      if let lifecycle {
        daemonRow(
          "Idle timeout",
          lifecycle.idleSeconds == 0 ? String(localized: "Never") : "\(lifecycle.idleSeconds) s")
        daemonRow("Source", lifecycle.source)
        if let remaining = lifecycle.stopsInSeconds {
          daemonRow("Stops in", "\(remaining) s")
        }
        daemonRow(
          "Attached clients",
          lifecycle.leases.isEmpty
            ? String(localized: "None") : lifecycle.leases.joined(separator: ", "))
      }
      if !ports.isEmpty {
        Text("Open ports").font(.headline)
        ForEach(ports) { port in
          HStack {
            Text(port.name).font(.body.monospaced())
            Spacer()
            Text(port.totalLines, format: .number).monospacedDigit().foregroundStyle(.secondary)
          }
        }
      }
      if let restURL { daemonRow("REST API", restURL) }
      if let restState {
        daemonRow(
          "REST listener",
          restState.listening ? String(localized: "Running") : String(localized: "Stopped"))
        daemonRow("Address", "\(restState.bind):\(restState.port)")
        daemonRow(
          "Authentication",
          restState.tokenRequired
            ? String(localized: "Token required") : String(localized: "No token required"))
        if let reason = restState.reason, !reason.isEmpty { Text(reason).foregroundStyle(.orange) }
      }
      DisclosureGroup("REST API settings") {
        Text(
          "Starting the REST listener exposes the devserial API on the configured network address."
        )
        .font(.callout).foregroundStyle(.secondary)
        HStack {
          TextField("Bind address (configured default)", text: $restBind).hostField()
          TextField("Port (configured default)", text: $restPort).hostField().frame(width: 105)
        }.textFieldStyle(.roundedBorder)
        SecureField("Bearer token (optional)", text: $restToken).hostField().textFieldStyle(
          .roundedBorder)
        HStack {
          Button("Refresh REST Status") { loadREST() }.disabled(working)
          Spacer()
          if restState?.listening == true {
            Button("Stop REST API…", role: .destructive) { pendingRESTStop = true }.disabled(
              working)
          } else {
            Button("Start REST API…") { pendingRESTStart = true }.disabled(working)
          }
        }
      }
      HStack {
        Text("Set idle timeout")
        TextField("Seconds, 0 means never", text: $idleSeconds).hostField().frame(width: 150)
        Button("Apply") { applyIdle() }.disabled(working || UInt64(idleSeconds) == nil)
      }
      if let message { Text(message).font(.callout).foregroundStyle(.secondary) }
      HStack {
        if loading || working { ProgressView().controlSize(.small) }
        Spacer()
        Button("Stop daemon…", role: .destructive) { pendingStop = true }.disabled(
          working || lifecycle == nil)
        Button("Refresh") { load() }.disabled(working)
        Button("Done") { dismiss() }
      }
    }
    .formScreen()
    .task { load() }
    .confirmationDialog("Stop daemon?", isPresented: $pendingStop, titleVisibility: .visible) {
      Button("Stop daemon", role: .destructive) {
        working = true
        Task {
          defer { working = false }
          do {
            _ = try await m.call("daemonStop", ["confirmed": "true"])
            dismiss()
            m.finish()
          } catch { message = error.localizedDescription }
        }
      }
      Button("Cancel", role: .cancel) {}
    } message: {
      Text("All ports on this daemon will close. Other clients will lose their connections.")
    }
    .confirmationDialog(
      "Start the REST API?", isPresented: $pendingRESTStart, titleVisibility: .visible
    ) {
      Button("Start REST API") { setREST(enabled: true) }
      Button("Cancel", role: .cancel) {}
    } message: {
      Text(
        "Clients on the configured network can reach the API. Review the bind address and authentication settings first."
      )
    }
    .confirmationDialog(
      "Stop the REST API?", isPresented: $pendingRESTStop, titleVisibility: .visible
    ) {
      Button("Stop REST API", role: .destructive) { setREST(enabled: false) }
      Button("Cancel", role: .cancel) {}
    } message: {
      Text("This disconnects clients using the daemon’s HTTP interface.")
    }
  }

  private func load() {
    loading = true
    Task {
      do {
        let reply = try await m.call("daemonStatus")
        lifecycle = reply.lifecycle
        ports = reply.daemonPorts ?? []
        restURL = reply.rest
        if let lifecycle { idleSeconds = String(lifecycle.idleSeconds) }
        restBind = reply.restState?.bind ?? restBind
        restPort = reply.restState.map { String($0.port) } ?? restPort
        restState = reply.restState
        if restState == nil {
          let restReply = try? await m.call("restStatus")
          restState = restReply?.restState
          restBind = restReply?.restState?.bind ?? restBind
          restPort = restReply.map { String($0.restState?.port ?? 0) } ?? restPort
        }
        message = nil
      } catch { message = error.localizedDescription }
      loading = false
    }
  }

  private func loadREST() {
    working = true
    Task {
      do {
        let reply = try await m.call("restStatus")
        restState = reply.restState
        restBind = reply.restState?.bind ?? restBind
        restPort = reply.restState.map { String($0.port) } ?? restPort
        message = nil
      } catch { message = error.localizedDescription }
      working = false
    }
  }

  private func setREST(enabled: Bool) {
    working = true
    Task {
      do {
        var fields: Fields = [:]
        if enabled {
          if !restBind.isEmpty { fields["bind"] = restBind }
          if !restPort.isEmpty { fields["port"] = restPort }
          if !restToken.isEmpty { fields["token"] = restToken }
        }
        let reply = try await m.call(enabled ? "restEnable" : "restDisable", fields)
        restState = reply.restState
        restURL =
          reply.restState?.listening == true
          ? "http\(reply.restState?.tls == true ? "s" : "")://\(reply.restState?.bind ?? ""):\(reply.restState?.port ?? 0)/v1"
          : nil
        restToken = ""
        message =
          enabled ? String(localized: "REST API started.") : String(localized: "REST API stopped.")
      } catch { message = error.localizedDescription }
      working = false
    }
  }

  @ViewBuilder private func daemonRow(_ title: LocalizedStringKey, _ value: String) -> some View {
    HStack(alignment: .firstTextBaseline) {
      Text(title).foregroundStyle(.secondary)
      Spacer()
      Text(value).multilineTextAlignment(.trailing).textSelection(.enabled)
    }
  }

  private func applyIdle() {
    guard let seconds = UInt64(idleSeconds) else { return }
    working = true
    Task {
      do {
        let reply = try await m.call("daemonSetIdle", ["seconds": String(seconds)])
        lifecycle = reply.lifecycle
        ports = reply.daemonPorts ?? ports
        restURL = reply.rest
        message = String(localized: "Daemon idle timeout updated.")
      } catch { message = error.localizedDescription }
      working = false
    }
  }
}

struct CaptureClearPane: View {
  @Environment(\.dismiss) private var dismiss
  let lineCount: Int
  let byteCount: Int
  let confirm: (Bool) -> Void
  @State private var archive = true

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Clear captured history").font(.title2.bold())
      Text(
        "This removes the saved capture for this port. Current clients will no longer be able to search or export the deleted lines."
      )
      .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      HStack {
        Text("Lines").foregroundStyle(.secondary)
        Spacer()
        Text(lineCount, format: .number).monospacedDigit()
      }
      HStack {
        Text("Data size").foregroundStyle(.secondary)
        Spacer()
        Text(ByteCountFormatter.string(fromByteCount: Int64(byteCount), countStyle: .file))
      }
      Toggle("Archive a copy before clearing", isOn: $archive)
      HStack {
        Spacer()
        Button("Cancel") { dismiss() }
        Button("Clear Capture", role: .destructive) { confirm(archive) }
      }
    }.formScreen()
  }
}

struct DeleteLinesPane: View {
  @Environment(\.dismiss) private var dismiss
  let side: String
  let lineID: Int64
  let count: Int
  let anchor: String
  let confirm: (Bool) -> Void
  @State private var archive = true

  var body: some View {
    VStack(alignment: .leading, spacing: 14) {
      Text("Delete captured lines").font(.title2.bold())
      Text(
        count == 0
          ? "There are no lines \(side) this one." : "Delete the \(count) lines \(side) this line?"
      )
      .font(.headline)
      Text(anchor).font(.body.monospaced()).textSelection(.enabled)
        .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
      if count > 0 {
        Text("The selected line stays. Deleted lines can only be restored from the archive copy.")
          .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        Toggle("Archive a copy before deleting", isOn: $archive)
      }
      HStack {
        Spacer()
        Button("Cancel") { dismiss() }
        Button("Delete Lines", role: .destructive) { confirm(archive) }.disabled(count == 0)
      }
    }.formScreen()
  }
}
