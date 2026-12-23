// Loaded into KWin while aurora-focus is active. Sends [[id, pid, visible], ...]
// to the daemon whenever that list changes, and does nothing in between.

let last = "";

function onCurrentDesktop(window) {
    if (window.onAllDesktops || window.desktops.length === 0) {
        return true;
    }
    // KWin 6.7 and later can show another desktop on every screen.
    const current = workspace.currentDesktopForScreen && window.output
        ? workspace.currentDesktopForScreen(window.output)
        : workspace.currentDesktop;
    return window.desktops.some(desktop => desktop.id === current.id);
}

function visible(window) {
    return !window.minimized && onCurrentDesktop(window) &&
        (window.activities.length === 0 ||
         window.activities.includes(workspace.currentActivity));
}

function send() {
    const list = JSON.stringify(workspace.windowList()
        .filter(window => window.pid > 1 && !window.deleted)
        .map(window => [String(window.internalId), window.pid, visible(window)]));
    if (list !== last) {
        last = list;
        callDBus("@ADDRESS@", "@PATH@", "@INTERFACE@", "Update", list);
    }
}

function watch(window) {
    for (const signal of ["minimizedChanged", "desktopsChanged",
                          "activitiesChanged", "outputChanged"]) {
        window[signal].connect(send);
    }
}

workspace.windowList().forEach(watch);
workspace.windowAdded.connect(window => { watch(window); send(); });
for (const signal of ["windowRemoved", "currentDesktopChanged", "desktopsChanged",
                      "currentActivityChanged", "screensChanged"]) {
    workspace[signal].connect(send);
}
send();
