// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
import SwiftUI

struct Line: Decodable, Identifiable {
  let id: Int64
  let time, text: String
  let sent: Bool
  let rawText, localTime: String?
}
struct Reply: Decodable {
  let error, session, state, host, fingerprint: String?
  let detail: String?
  let secret: Bool?
  let screen: TerminalScreen?
  let released, dryRun: Bool?
  let archive, path, fileName: String?
  let lifecycle: DaemonLifecycle?
  let daemonPorts: [DaemonPortInfo]?
  let rest: String?
  let restState: RestStateInfo?
  let chunks: [ByteChunk]?
  let nextAfterId, firstId, lastId, generation: Int64?
  let keyboard: TerminalKeyboard?
  let bytes, lineCount, byteCount: Int?
  let baud, dataBits, parity, stopBits, flow, summary, result: String?
  let prompt: String?
  let history: [String]?
  let lines: [Line]?
  let ports, hosts: [String]?
}

@MainActor final class Monitor: ObservableObject {
  @Published var launchCommand = ""
  @Published var canConnect = false
  @Published var session = ""
  @Published var state = "offline"
  @Published var error: String?
  @Published var busy = false
  @Published var port = ""
  @Published var ports: [String] = []
  @Published var hosts: [String] = []
  @Published var host = ""
  @Published var code = ""
  @Published var remote = false
  @Published var demo = false
  @Published var paused = false
  @Published var detail = ""
  @Published var prompt = ""
  @Published var secret = false
  @Published var invitation = ""
  @Published var fingerprint = ""
  @Published var lines: [Line] = []
  @Published var query = ""
  @Published var results: [Line] = []
  @Published var generation = 0
  @Published var searched = false

  var options: Fields = [:]

  func call(_ op: String, _ extra: Fields = [:]) async throws -> Reply {
    var request = options.filter { ["socket", "config"].contains($0.key) }
    request["host"] = remote ? (invitation.isEmpty ? host : invitation) : ""
    #if os(iOS)
      if let destination = request["host"], !destination.isEmpty, !destination.contains("://") {
        request["host"] = "devserial://" + destination
      }
    #endif
    request["op"] = op
    request["session"] = session
    return try await RustCore.shared.call(request.merging(extra) { _, rhs in rhs })
  }

  func perform(_ action: @escaping @MainActor () async throws -> Void) {
    guard !busy else { return }
    busy = true
    error = nil
    Task {
      defer { busy = false }
      do { try await action() } catch { self.error = error.localizedDescription }
    }
  }

  func open(_ fields: Fields) {
    perform {
      let response = try await self.call("open", fields)
      guard let id = response.session else {
        throw BridgeFailure(message: String(localized: "Could not start monitoring."))
      }
      self.port = fields["port"] ?? ""
      self.demo = self.port == "demo" && (fields["host"] ?? self.host).isEmpty
      self.state = "retrying"
      if !self.remote && !self.demo { Recent.add(self.port) }
      self.session = id
      self.code = ""
    }
  }

  func finish() {
    let id = session
    guard !id.isEmpty else { return }
    session = ""
    Task { _ = try? await RustCore.shared.call(["op": "close", "session": id]) }
    lines = []
    detail = ""
    secret = false
    prompt = ""
    invitation = ""
    fingerprint = ""
    results = []
    query = ""
    port = ""
    error = nil
    paused = false
  }

  func refresh() async throws {
    let expected = remote ? host : ""
    let found = try await call("ports").ports ?? []
    guard !Task.isCancelled, session.isEmpty, expected == (remote ? host : "") else { return }
    ports = found.filter { $0 != "demo" }
    #if os(iOS)
      if !remote {
        if !ports.contains(port) { port = "" }
        error = nil
      }
    #endif
    searched = true
  }

  func follow() async {
    let id = session
    var failures = 0
    while !Task.isCancelled && !id.isEmpty && id == session {
      do {
        let cursor = lines.last?.id ?? 0
        let response = try await call("poll", ["after": String(cursor)])
        try Task.checkCancellation()
        guard session == id else { return }
        state = response.state ?? "offline"
        detail = response.detail ?? ""
        secret = response.secret ?? false
        prompt = response.prompt ?? ""
        if failures > 0 {
          error = nil
          failures = 0
        }
        if !paused, let batch = response.lines, !batch.isEmpty {
          lines.append(contentsOf: batch.filter { $0.id > cursor })
          if lines.count > 5000 { lines.removeFirst(lines.count - 5000) }
        }
      } catch {
        guard !Task.isCancelled, session == id else { return }
        state = "retrying"
        self.error = error.localizedDescription
        failures = min(failures + 1, 6)
      }
      try? await Task.sleep(
        nanoseconds: UInt64(
          max(
            0.35,
            min(2, UserDefaults.standard.object(forKey: "monitor.interval") as? Double ?? 0.35))
            * 1e9) << failures)
    }
  }

  func action(_ op: String, _ fields: Fields = [:]) {
    perform {
      _ = try await self.call(op, fields)
      self.generation += 1
    }
  }
}

struct Workspace: View {
  let options: Fields
  @StateObject private var m = Monitor()
  @State private var initialized = false
  @State private var guide = false
  @State private var preferences = false
  @AppStorage("monitor.startDemo") var demoAtLaunch = false
  @Environment(\.scenePhase) private var phase
  var body: some View {
    Group {
      #if os(iOS)
        NavigationStack {
          Connection().navigationTitle("devserial")
            .navigationDestination(
              isPresented: Binding(get: { !m.session.isEmpty }, set: { if !$0 { m.finish() } })
            ) { Console() }
        }
      #else
        if m.session.isEmpty { Connection().navigationTitle("devserial") } else { Console() }
      #endif
    }
    .environmentObject(m)
    .focusedSceneValue(
      \.launcher,
      MonitorActions(
        disabled: m.busy || !m.session.isEmpty
          ? ["demo", "discover", "connect", "open"] : m.canConnect ? [] : ["connect"]
      ) { id in
        if id == "guide" {
          guide = true
        } else if id == "preferences" {
          preferences = true
        } else if m.session.isEmpty {
          m.launchCommand = id
        }
      }
    )
    .sheet(isPresented: $guide) { Guide() }
    .sheet(isPresented: $preferences) { MonitorPreferences() }
    .onAppear {
      guard !initialized else { return }
      initialized = true
      m.options = options
      m.host = options["host"] ?? ""
      #if os(iOS)
        FileManager.default.changeCurrentDirectoryPath(NSHomeDirectory())
        m.remote = true
        #if DS_USB_DRIVER && targetEnvironment(simulator) && DEBUG
          if UIDevice.current.userInterfaceIdiom == .pad
            && ProcessInfo.processInfo.arguments.contains("--usb")
          {
            m.remote = false
          }
        #endif
      #else
        m.remote = !m.host.isEmpty
      #endif
      if options["demo"] == "1"
        || (demoAtLaunch && options["port"] == nil && (options["database"] ?? "").isEmpty
          && options["smoke"] != "1")
      {
        m.open(["port": "demo", "host": ""])
      } else if options["port"] != nil {
        m.open(options)
      }
    }
    .task(id: "\(m.session)-\(m.remote)-\(m.generation)-\(phase)") {
      #if os(iOS)
        guard phase == .active else { return }
      #endif
      if !m.session.isEmpty {
        await m.follow()
        return
      }
      #if os(macOS) || DS_USB_DRIVER
        while !m.remote && m.session.isEmpty && !Task.isCancelled {
          if !m.busy {
            do { try await m.refresh() } catch {
              if !Task.isCancelled {
                m.error = error.localizedDescription
                #if os(iOS)
                  m.searched = true
                  m.port = ""
                  m.ports = []
                  return
                #endif
              }
            }
          }
          try? await Task.sleep(nanoseconds: 2_000_000_000)
        }
      #endif
    }
    .onOpenURL { url in
      guard url.scheme == "devserial", m.session.isEmpty else { return }
      m.perform {
        let info = try await m.call("link", ["url": url.absoluteString])
        m.remote = true
        m.host = info.host ?? ""
        m.code = ""
        m.fingerprint = info.fingerprint ?? ""
        m.invitation = url.absoluteString
      }
    }
    .onDisappear { m.finish() }
  }
}

struct Connection: View {
  @EnvironmentObject var m: Monitor
  @AppStorage("monitor.baud") var baud = "115200"
  @State private var bits = "8"
  @State private var stops = "1"
  @State private var parity = "none"
  @State private var flow = "none"
  @FocusState private var focusPort: Bool
  @State private var advanced = false
  @State private var scanned = false
  var ready: Bool {
    guard !m.port.isEmpty, let rate = UInt32(baud), rate > 0 else { return false }
    #if os(iOS)
      if !m.remote { return m.ports.contains(m.port) }
    #endif
    return !m.remote || !m.host.isEmpty
  }
  var showPortField: Bool {
    #if os(iOS)
      return m.remote
    #else
      return true
    #endif
  }
  var showSettings: Bool { m.remote ? !m.host.isEmpty : showPortField || !m.port.isEmpty }
  func connect() {
    guard ready else { return }
    m.open([
      "port": m.port, "baud": baud, "dataBits": bits, "stopBits": stops,
      "parity": parity, "flow": flow,
    ])
  }
  @State private var homeGuide = false
  @State private var homeSettings = false
  func launch(_ id: String) {
    guard !id.isEmpty else { return }
    if id == "guide" { homeGuide = true }
    if id == "preferences" { homeSettings = true }
    m.launchCommand = ""
    if id == "demo" { m.open(["port": "demo", "host": ""]) }
    if id == "connect" { connect() }
    if id == "discover" {
      m.remote = true
      m.perform {
        m.hosts = try await m.call("discover").hosts ?? []
        scanned = true
      }
    }
    if id == "open" { focusPort = true }
    if id.hasPrefix("recent:") {
      m.remote = false
      DispatchQueue.main.async {
        m.port = String(id.dropFirst(7))
        focusPort = true
      }
    }
  }
  @ViewBuilder func sourceFields(spacious: Bool) -> some View {
    #if os(macOS)
      Picker("Connection", selection: $m.remote) {
        Text("This Mac").tag(false)
        Text("Remote").tag(true)
      }.pickerStyle(.segmented).labelsHidden()
    #elseif DS_USB_DRIVER
      if UIDevice.current.userInterfaceIdiom == .pad {
        Picker("Connection", selection: $m.remote) {
          Label("USB", systemImage: "cable.connector").tag(false)
          Label("Network", systemImage: "network").tag(true)
        }.pickerStyle(.segmented).labelsHidden()
      }
      if !m.remote {
        if m.ports.isEmpty {
          if spacious {
            Image(systemName: "cable.connector").font(.system(size: 46))
              .foregroundStyle(Color.accentColor).accessibilityHidden(true).padding(.top, 12)
            Text("Connect a USB adapter").font(.title3.bold())
          } else {
            Label("Connect a USB adapter", systemImage: "cable.connector").font(.headline)
          }
          Text(
            "On an iPad with an M-series chip, enable devserial in Settings → General → Drivers. Then attach a supported adapter."
          ).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            .multilineTextAlignment(spacious ? .center : .leading)
            .frame(maxWidth: spacious ? 510 : .infinity)
          if spacious {
            Text(verbatim: "CP210x   ·   CH340 / CH341   ·   FT232R / FT-X   ·   Pico CDC")
              .font(.footnote.weight(.medium)).foregroundStyle(.secondary)
              .multilineTextAlignment(.center).padding(.vertical, 8)
          }
          if m.error != nil {
            Button("Try again") {
              m.error = nil
              m.generation += 1
            }
          }
        } else {
          ForEach(m.ports, id: \.self) { name in
            Button {
              m.port = name
            } label: {
              HStack {
                Image(systemName: m.port == name ? "checkmark.circle.fill" : "circle")
                VStack(alignment: .leading) {
                  Text(
                    verbatim: String(name.dropFirst(4).split(separator: "-").first ?? "USB")
                  ).font(.headline)
                  Text(verbatim: String(name.dropFirst(4))).font(.caption.monospaced())
                    .foregroundStyle(.secondary).lineLimit(2)
                }
                Spacer()
              }.contentShape(Rectangle())
            }.buttonStyle(.plain)
          }
          if m.port.contains("-attachment-") {
            Text("No unique serial number. Select this adapter again after unplugging it.")
              .font(.footnote).foregroundStyle(.secondary)
          }
        }
      }
    #endif
    if m.remote { remoteFields }
  }
  @ViewBuilder var portFields: some View {
    if m.searched && m.ports.isEmpty {
      Text(
        m.remote
          ? "No serial ports found on the host."
          : "Plug in a USB device. Available ports appear here automatically."
      )
      .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
    }
    if showPortField {
      HStack {
        TextField("Serial port", text: $m.port).hostField().focused($focusPort)
        if !m.ports.isEmpty {
          Menu {
            ForEach(m.ports, id: \.self) { name in Button(name) { m.port = name } }
          } label: {
            Label("Available ports", systemImage: "cable.connector")
          }
        }
      }
    }
  }
  var baudField: some View {
    HStack {
      Text("Baud rate")
      Spacer()
      TextField("Baud rate", text: $baud).hostField().frame(width: 105)
      Menu {
        ForEach(
          ["9600", "19200", "38400", "57600", "115200", "230400", "460800", "921600"],
          id: \.self
        ) { rate in
          Button(rate) { baud = rate }
        }
      } label: {
        Label("Baud rate", systemImage: "chevron.down.circle").labelStyle(.iconOnly)
      }.fixedSize()
    }
  }
  @ViewBuilder func setting<Options: View>(
    _ label: LocalizedStringKey, selection: Binding<String>, spacious: Bool,
    @ViewBuilder options: () -> Options
  ) -> some View {
    let picker = Picker(label, selection: selection, content: options)
    #if os(iOS)
      if spacious {
        Divider()
        LabeledContent {
          picker.pickerStyle(.menu).labelsHidden()
        } label: {
          Text(label)
        }.frame(minHeight: 56)
      } else {
        picker
      }
    #else
      picker
    #endif
  }
  @ViewBuilder func lineFields(spacious: Bool) -> some View {
    setting("Data bits", selection: $bits, spacious: spacious) {
      ForEach(["5", "6", "7", "8"], id: \.self) { Text($0) }
    }
    setting("Stop bits", selection: $stops, spacious: spacious) {
      ForEach(["1", "2"], id: \.self) { Text($0) }
    }
    setting("Parity", selection: $parity, spacious: spacious) {
      Text("None").tag("none")
      Text("Even").tag("even")
      Text("Odd").tag("odd")
    }
    setting("Flow control", selection: $flow, spacious: spacious) {
      Text("None").tag("none")
      Text("Hardware").tag("hardware")
      Text("Software").tag("software")
    }
  }
  var connectAction: some View {
    PrimaryAction(label: "Connect", busy: m.busy) {
      connect()
    }.disabled(!ready)
  }
  var demoAction: some View {
    Button {
      m.open(["port": "demo", "host": ""])
    } label: {
      Label("Try the demo device", systemImage: "play.circle.fill")
    }.buttonStyle(.borderless).disabled(m.busy)
  }

  #if os(iOS)
    @Environment(\.dynamicTypeSize) private var typeSize
    func tabletLayout(columns: Bool) -> some View {
      let layout =
        columns
        ? AnyLayout(HStackLayout(alignment: .top, spacing: 24))
        : AnyLayout(VStackLayout(spacing: 28))
      return VStack(alignment: .leading, spacing: 26) {
        VStack(alignment: .leading, spacing: 6) {
          Text("Serial monitor").font(.title.bold()).accessibilityAddTraits(.isHeader)
          Text("Choose a device to see its messages and send commands.").foregroundStyle(.secondary)
        }
        layout {
          VStack(alignment: .leading, spacing: 12) {
            Label("Connection", systemImage: "cable.connector").font(.headline)
            VStack(spacing: 18) {
              sourceFields(spacious: true)
              if m.remote && showSettings { portFields }
            }.frame(maxWidth: .infinity).padding(22)
              .background(
                Color(uiColor: .secondarySystemGroupedBackground),
                in: RoundedRectangle(cornerRadius: 22))
            if let error = m.error { Notice(reason: error) }
            demoAction.frame(maxWidth: .infinity, minHeight: 44)
          }.frame(maxWidth: .infinity)
          VStack(alignment: .leading, spacing: 12) {
            Label("Serial settings", systemImage: "slider.horizontal.3").font(.headline)
            VStack(spacing: 0) {
              baudField.frame(minHeight: 60)
              lineFields(spacious: true)
            }.padding(.horizontal, 22).padding(.vertical, 5)
              .background(
                Color(uiColor: .secondarySystemGroupedBackground),
                in: RoundedRectangle(cornerRadius: 22))
            connectAction
          }.frame(maxWidth: .infinity)
        }.textFieldStyle(.roundedBorder).disabled(m.busy)
      }.padding(.horizontal, 36).padding(.vertical, 24)
        .frame(maxWidth: columns ? 1220 : 820).frame(maxWidth: .infinity)
    }
  #endif

  var body: some View {
    GeometryReader { available in
      #if os(iOS)
        if UIDevice.current.userInterfaceIdiom == .pad && available.size.width >= 580 {
          ScrollView {
            tabletLayout(
              columns: available.size.width >= 900 && available.size.width > available.size.height
                && !typeSize.isAccessibilitySize)
          }.background(Color(uiColor: .systemGroupedBackground))
        } else {
          compactLayout(height: available.size.height)
        }
      #else
        compactLayout(height: available.size.height)
      #endif
    }
    .sheet(isPresented: $homeGuide) { Guide() }
    .sheet(isPresented: $homeSettings) { MonitorPreferences() }
    .onAppear { m.canConnect = ready }
    .monitorChange(of: ready) { m.canConnect = $0 }
    .monitorChange(of: m.launchCommand, perform: launch)
    #if os(iOS)
      .toolbar {
        if UIDevice.current.userInterfaceIdiom == .pad {
          ToolbarItemGroup(placement: .topBarTrailing) {
            Button("Quick start", systemImage: "questionmark.circle") { homeGuide = true }
            Button("Settings…", systemImage: "gearshape") { homeSettings = true }
          }
        } else {
          ToolbarItem {
            Menu {
              Button("Quick start") { m.launchCommand = "guide" }
              Button("Settings…") { m.launchCommand = "preferences" }
            } label: {
              Label("Actions", systemImage: "ellipsis.circle")
            }
          }
        }
      }
    #endif
    .monitorChange(of: m.remote) { _ in reset() }
    .monitorChange(of: m.host) { _ in reset() }
  }

  func compactLayout(height: CGFloat) -> some View {
    ScrollView {
      VStack(spacing: 18) {
        Heading(
          icon: "cable.connector", title: "Serial monitor",
          subtitle: "Choose a device to see its messages and send commands.")
        VStack(spacing: 14) {
          sourceFields(spacious: false)
          if showSettings {
            portFields
            baudField
            DisclosureGroup("Serial settings", isExpanded: $advanced) {
              lineFields(spacious: false)
            }
            connectAction
          }
        }.connectionCard().textFieldStyle(.roundedBorder).disabled(m.busy)
        if let error = m.error { Notice(reason: error) }
        demoAction
      }.padding(24).frame(maxWidth: 484).frame(
        maxWidth: .infinity, minHeight: height)
    }
  }
  func reset() {
    m.ports = []
    m.port = ""
    m.searched = false
    m.error = nil
  }
  @ViewBuilder var remoteFields: some View {
    Button {
      m.perform {
        m.hosts = try await m.call("discover").hosts ?? []
        scanned = true
      }
    } label: {
      Label("Find nearby hosts", systemImage: "antenna.radiowaves.left.and.right")
    }
    if scanned && m.hosts.isEmpty {
      Text("No host found. Check Wi-Fi or enter an address.").font(.callout)
    }
    ForEach(m.hosts, id: \.self) { host in
      Button(host) {
        m.invitation = ""
        m.fingerprint = ""
        m.host = host
      }
    }
    TextField(
      "Host address",
      text: Binding(
        get: { m.host },
        set: {
          m.invitation = ""
          m.fingerprint = ""
          m.host = $0
        })
    ).hostField()
    if !m.fingerprint.isEmpty {
      Text(m.fingerprint).font(.caption.monospaced()).textSelection(.enabled)
    }
    if !m.host.isEmpty {
      HStack {
        SecureField("Pairing code", text: $m.code).hostField()
        Button("Pair") {
          m.perform {
            let response = try await m.call("pair", ["code": m.code])
            m.code = ""
            if let host = response.host { m.host = host }
            m.invitation = ""
            try await m.refresh()
          }
        }.disabled(m.host.isEmpty || m.code.isEmpty)
      }
      Button("Find ports") { m.perform { try await m.refresh() } }.disabled(m.host.isEmpty)
      Divider()
    }
  }
}
