import Foundation
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder
import SwiftUI

typealias Fields = [String: String]

struct BridgeFailure: LocalizedError {
  let message: String
  var errorDescription: String? { message }
}

// All Rust calls are serialized away from the main actor. In particular,
// polling must never block keyboard, menu or window event handling.
actor RustCore {
  static let shared = RustCore()
  func call(_ fields: Fields) throws -> Reply {
    let data = try JSONEncoder().encode(fields)
    let result = String(decoding: data, as: UTF8.self).withCString { monitor_request($0) }
    guard let result else {
      throw BridgeFailure(message: String(localized: "The monitor did not respond."))
    }
    defer { monitor_free(result) }
    let bytes = Data(bytes: result, count: strlen(result))
    let reply = try JSONDecoder().decode(Reply.self, from: bytes)
    if let message = reply.error { throw BridgeFailure(message: message) }
    return reply
  }
}

func copyText(_ text: String) {
  #if os(macOS)
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(text, forType: .string)
  #else
    UIPasteboard.general.string = text
  #endif
}

struct Status: View {
  let state: String
  var label: LocalizedStringKey {
    switch state {
    case "demo": return "Simulation"
    case "connected": return "Connected"
    case "retrying": return "Reconnecting"
    case "paused": return "Paused"
    case "archive": return "Saved capture"
    default: return "Disconnected"
    }
  }
  var body: some View {
    HStack(spacing: 6) {
      Circle().fill(
        state == "connected"
          ? Color.green
          : state == "demo" ? .accentColor : state == "retrying" ? .orange : .secondary
      )
      .frame(width: 8, height: 8).accessibilityHidden(true)
      Text(label).font(.subheadline.weight(.medium))
    }.accessibilityElement(children: .combine)
  }
}

struct Heading: View {
  let icon: String
  let title: LocalizedStringKey
  let subtitle: LocalizedStringKey
  var body: some View {
    VStack(spacing: 10) {
      Image(systemName: icon)
        .symbolRenderingMode(.hierarchical).font(.system(size: 44, weight: .medium))
        .foregroundStyle(Color.accentColor).accessibilityHidden(true).padding(.bottom, 3)
      Text(title).font(.title.bold())
      Text(subtitle).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
    }.multilineTextAlignment(.center).frame(maxWidth: .infinity).padding(.vertical, 12)
  }
}

struct Notice: View {
  let reason: String
  var body: some View {
    VStack(alignment: .leading, spacing: 5) {
      Label("Connection needs attention", systemImage: "exclamationmark.triangle.fill")
        .symbolRenderingMode(.multicolor).font(.headline)
      Text(reason).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
        .font(.callout).foregroundStyle(.secondary)
    }.frame(maxWidth: .infinity, alignment: .leading).padding(12)
      .background(Color.orange.opacity(0.10), in: RoundedRectangle(cornerRadius: 12))
  }
}

struct Blank: View {
  let icon: String
  let title: LocalizedStringKey
  var body: some View {
    VStack(spacing: 12) {
      Image(systemName: icon).font(.largeTitle).accessibilityHidden(true)
      Text(title).font(.headline).multilineTextAlignment(.center)
    }.foregroundStyle(.secondary).padding().frame(maxWidth: .infinity, maxHeight: .infinity)
  }
}

struct PrimaryAction: View {
  let label: LocalizedStringKey
  let busy: Bool
  let action: () -> Void
  var body: some View {
    Button(action: action) {
      HStack {
        if busy { ProgressView().controlSize(.small) }
        Text(label).fontWeight(.semibold)
      }.frame(maxWidth: .infinity, minHeight: 25)
    }.buttonStyle(.borderedProminent).controlSize(.large).disabled(busy)
  }
}

extension View {
  // The one-argument overload is needed for the macOS 12 deployment target.
  @ViewBuilder func monitorChange<Value: Equatable>(
    of value: Value, perform action: @escaping (Value) -> Void
  ) -> some View {
    if #available(macOS 14, iOS 17, *) {
      onChange(of: value) { _, latest in action(latest) }
    } else {
      onChange(of: value, perform: action)
    }
  }

  func connectionCard() -> some View {
    self.padding(18)
      .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
      .overlay(
        RoundedRectangle(cornerRadius: 18, style: .continuous).strokeBorder(
          .secondary.opacity(0.16)))
  }

  @ViewBuilder func hostField() -> some View {
    #if os(iOS)
      self.textInputAutocapitalization(.never).autocorrectionDisabled().keyboardType(.asciiCapable)
    #else
      self
    #endif
  }

  @ViewBuilder func formScreen() -> some View {
    #if os(macOS)
      ScrollView { self.padding(22) }.frame(
        minWidth: 430, idealWidth: 500, minHeight: 340, idealHeight: 540, maxHeight: 680
      ).textFieldStyle(.roundedBorder)
    #else
      ScrollView { self.padding() }
    #endif
  }
}

#if os(macOS)
  private var launchOptions: Fields = [:]

  @_cdecl("monitor_run")
  public func monitorRun(_ input: UnsafePointer<CChar>) {
    launchOptions =
      (try? JSONDecoder().decode(Fields.self, from: Data(bytes: input, count: strlen(input))))
      ?? [:]

    MonitorApp.main()
  }

  final class MonitorDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
      NSApp.setActivationPolicy(.regular)
      if FileManager.default.fileExists(
        atPath: Bundle.main.bundlePath + "/Contents/Frameworks/Sparkle.framework")
      {
        _ = monitor_updates(false)
      }
      // Direct CLI launches can lack the Launch Services open-application event.
      DispatchQueue.main.async {
        guard !NSApp.windows.contains(where: { $0.canBecomeMain }) else { return }
        for menu in NSApp.mainMenu?.items.compactMap(\.submenu) ?? [] {
          if let index = menu.items.firstIndex(where: {
            $0.keyEquivalent == "n" && $0.keyEquivalentModifierMask == .command
          }) {
            menu.performActionForItem(at: index)
            return
          }
        }
      }
      NSApp.activate(ignoringOtherApps: true)
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
  }
#endif

#if os(iOS)
  @main
#endif
struct MonitorApp: App {
  #if os(macOS)
    @NSApplicationDelegateAdaptor(MonitorDelegate.self) var delegate
  #endif
  var body: some Scene {
    WindowGroup {
      #if os(macOS)
        Workspace(options: launchOptions)
          .frame(minWidth: 720, idealWidth: 1030, minHeight: 530, idealHeight: 710)
          .onAppear {
            let smoke = launchOptions["smoke"] == "1"
            launchOptions = launchOptions.filter { ["socket", "config", "host"].contains($0.key) }
            if smoke {
              DispatchQueue.main.asyncAfter(deadline: .now() + 1) {
                guard let window = NSApp.windows.first(where: { $0.isVisible }),
                  NSApp.mainMenu != nil
                else { exit(1) }
                window.setContentSize(NSSize(width: 850, height: 600))
                NSApp.terminate(nil)
              }
            }
          }
      #else
        Workspace(
          options: ProcessInfo.processInfo.arguments.contains("--demo") ? ["demo": "1"] : [:])
      #endif
    }
    .commands { MonitorCommands() }
    #if os(macOS)
      .commands {

        CommandGroup(after: .appInfo) {
          if Bundle.main.url(forResource: "Sparkle", withExtension: "framework", subdirectory: nil)
            != nil
            || FileManager.default.fileExists(
              atPath: Bundle.main.bundlePath + "/Contents/Frameworks/Sparkle.framework")
          {
            Button("Check for Updates…") { _ = monitor_updates(true) }
          }
        }
      }
    #endif
    #if os(macOS)
      Settings { MonitorPreferences() }
    #endif
  }
}
