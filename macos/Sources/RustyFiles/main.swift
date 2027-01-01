import AppKit

// `RustyFiles --state`: the running rustyfiles' open folders and selection as JSON, when allowed (StateAPI)
if CommandLine.arguments.dropFirst().first == "--state" { exit(StateAPI.cliMain()) }
// `RustyFiles --search "<query>" [--limit 50]`: query the optional fast search index as JSON (issue #8517)
if let firstArg = CommandLine.arguments.dropFirst().first, firstArg == "--search" || firstArg.hasPrefix("--search=") {
    exit(SearchAPI.cliMain(Array(CommandLine.arguments.dropFirst())))
}
// `RustyFiles --dds-pub <topic>`: broadcast a Darwin `<notify.h>` DDS event to running instances
if CommandLine.arguments.dropFirst().first == "--dds-pub", let topic = CommandLine.arguments.dropFirst(2).first {
    exit(ddsPublish(topic: topic) ? 0 : 1)
}

// Velopack's hooks, and an update downloaded before put in place, come first (rf-mac updates.rs)
updatesStartup()

MainActor.assumeIsolated {
    let app = NSApplication.shared
    let delegate = AppDelegate()
    app.delegate = delegate
    app.setActivationPolicy(.regular)
    app.run()
}
