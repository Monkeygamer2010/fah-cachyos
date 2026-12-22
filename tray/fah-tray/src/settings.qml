// The settings window: every setting of the tray in one window that stays
// open until you close it. (On Plasma a tray menu closes after every click,
// so a menu full of settings had to be opened again for each change.)
//
// The tray (settings_window.rs) runs this with Qt's own `qml6` program, in
// KDE's desktop style, like the schedule editor. The two talk like this:
//
// - The tray writes everything this window shows to a JSON file, the state
//   file (its path comes after "--" on the command line), whenever any of
//   it changes. The window reads that file four times a second (`load`).
// - Each change you make is printed as one line starting with
//   FAH-TRAY-CHANGE, naming that one change (`send`). The tray checks it,
//   uses it and saves the settings file at once. The next state file shows
//   the result here; if the tray did not accept the change, it says why,
//   and the window shows that under the field in red.
//
// The window only sends what you just did, never values on its own, so a
// setting that changed elsewhere meanwhile (say, in the settings file) is
// never overwritten with an old value.

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

ApplicationWindow {
    id: root
    visible: true
    width: 720
    height: 860
    minimumWidth: 560
    minimumHeight: 360
    title: "Settings – Folding@home"

    // --- Talking to the tray ---------------------------------------------------

    readonly property var args: {
        const all = Qt.application.arguments
        const at = all.indexOf("--")
        return at >= 0 ? all.slice(at + 1) : []
    }
    readonly property string stateFile: args.length > 0 ? args[0] : ""
    // "selftest": only for the tray's tests (see `runSelfTest` at the end).
    readonly property bool selfTest: args.indexOf("selftest") >= 0

    // What the state file said last (`null` until it was read).
    property var s: null
    property string lastText: ""
    // How many changes this window sent, and how often the tray asked to
    // bring it to the front.
    property int sent: 0
    property int raised: 0
    // The most programs using the GPU that were shown at once.
    property int programRows: 0
    // The settings file has a mistake: the settings kept in it cannot be
    // changed until it is fixed or reset.
    readonly property bool locked: s !== null && s.file_problem !== null

    // Each control shows the state file's value again when this comes.
    signal synced()
    // For the tests: each control does what you would do (see the end).
    signal selfTestNow()

    // Prints one change for the tray, on one line of plain ASCII (anything
    // else is written as \uXXXX, which JSON reads back as it was).
    function send(message) {
        sent += 1
        const line = JSON.stringify(message).replace(/[\u007f-￿]/g,
            c => "\\u" + ("000" + c.charCodeAt(0).toString(16)).slice(-4))
        console.log("FAH-TRAY-CHANGE " + line)
    }

    // Reads the state file. The tray replaces it in one go (it writes a new
    // file and renames it), so it is never read half-written.
    function load() {
        const request = new XMLHttpRequest()
        request.open("GET", "file://" + encodeURI(stateFile), false)
        request.send(null)
        const text = request.responseText
        if (!text || text === lastText)
            return
        let next
        try {
            next = JSON.parse(text)
        } catch (error) {
            return
        }
        lastText = text
        const raise = s !== null && next.raise !== raised
        raised = next.raise
        s = next
        programRows = Math.max(programRows, s.auto_pause.ignore.using_gpu.length)
        // Until the tray has handled every change sent from here, the
        // controls keep what was just chosen in them, so it does not flick
        // back for a moment.
        if (s.handled >= sent)
            synced()
        if (raise)
            bringToFront()
    }

    // "Settings…" in the tray menu while this window is open.
    function bringToFront() {
        if (root.visibility === Window.Minimized)
            root.showNormal()
        root.raise()
        root.requestActivate()
    }

    // Why the tray did not accept the last change to `field`, or "".
    function problemFor(field) {
        return s !== null && s.problems[field] ? s.problems[field] : ""
    }

    Timer {
        interval: 250
        repeat: true
        running: true
        onTriggered: root.load()
    }

    Component.onCompleted: {
        load()
        console.log("FAH-TRAY-READY")
        if (selfTest)
            selfTestTimer.start()
    }

    // --- Pieces used more than once ----------------------------------------------

    // A group's title: "Auto-pause", "Fans", "General".
    component Heading: Label {
        Layout.fillWidth: true
        Layout.topMargin: 14
        font.bold: true
        font.pointSize: Qt.application.font.pointSize * 1.25
    }

    // The name of a setting that has more than one control.
    component Name: Label {
        Layout.fillWidth: true
        Layout.topMargin: 8
        font.bold: true
        wrapMode: Text.WordWrap
    }

    // A setting's one-line description, or another short explanation.
    component Note: Label {
        Layout.fillWidth: true
        wrapMode: Text.WordWrap
        opacity: 0.75
        visible: text !== ""
    }

    // Why a change was not used, in red, under its field.
    component Problem: Label {
        Layout.fillWidth: true
        wrapMode: Text.WordWrap
        color: "#da4453"
        visible: text !== ""
    }

    // A setting that is on or off: a checkbox with the setting's name, its
    // description, and why it is unavailable (if it is).
    component SwitchRow: ColumnLayout {
        id: switchRow
        // The window (for `send` and its signals), and the setting as the
        // state file has it: key, name, description, on, unavailable.
        required property var w
        property var entry: null
        // The settings file has a mistake (only for settings kept in it).
        property bool lockedOut: false
        Layout.fillWidth: true
        Layout.topMargin: 6
        spacing: 2

        function sync() {
            if (entry)
                box.checked = entry.on
        }
        // The tests: tick the box as it is now shown, as you could.
        function selfTest() {
            if (visible && box.enabled)
                box.toggled()
        }
        Connections {
            target: switchRow.w
            function onSynced() { switchRow.sync() }
            function onSelfTestNow() { switchRow.selfTest() }
        }
        Component.onCompleted: sync()

        CheckBox {
            id: box
            text: switchRow.entry ? switchRow.entry.name : ""
            enabled: switchRow.entry !== null && !switchRow.entry.unavailable
                     && !switchRow.lockedOut
            onToggled: switchRow.w.send({ switch: switchRow.entry.key, on: checked })
        }
        Note { text: switchRow.entry ? switchRow.entry.description : "" }
        Note {
            text: switchRow.entry && switchRow.entry.unavailable
                  ? "Unavailable: " + switchRow.entry.unavailable : ""
        }
    }

    // A setting with a list of choices: its name and the list, then its
    // description. Numbers and the fan speed also have "Custom…" at the end
    // of the list, which opens a field to type a value into.
    component ChoiceRow: ColumnLayout {
        id: choiceRow
        // The window, and the setting as the state file has it: key, name,
        // description, value, choices, custom (and for the fans a hint).
        required property var w
        property var entry: null
        property bool lockedOut: false
        // The value of "Custom…" in the list: not a value any setting has
        // ("custom" is one: the fan app Custom commands).
        readonly property string customMark: "[custom…]"
        // "Custom…" was chosen: the field shows until a value is set.
        property bool editing: false
        property string valueWhenEditing: ""
        readonly property string problem: entry ? w.problemFor(entry.key) : ""
        Layout.fillWidth: true
        Layout.topMargin: 6
        spacing: 2

        function sync() {
            if (!entry)
                return
            const items = entry.choices.slice()
            if (entry.custom)
                items.push({ value: customMark, text: entry.custom.text })
            // A new list only when it changed (it closes an open list).
            const text = JSON.stringify(items)
            if (text !== box.listText) {
                box.listText = text
                box.model = items
            }
            if (editing && (problem !== "" || entry.value === valueWhenEditing)) {
                box.currentIndex = items.length - 1
            } else {
                editing = false
                box.currentIndex = box.indexOfValue(entry.value)
            }
        }
        function startEditing() {
            valueWhenEditing = entry.value
            editing = true
            field.text = entry.custom.value
            field.forceActiveFocus()
        }
        // The tests: choose what is shown, then type in the value shown.
        // Greyed out (a mistake in the settings file, say) while the field
        // for "Custom…" was open: Set must send nothing.
        function selfTest() {
            if (!visible)
                return
            if (!box.enabled) {
                if (entry.custom && entry.custom.value !== "") {
                    editing = true
                    field.text = entry.custom.value
                    if (setButton.enabled)
                        setButton.clicked()
                }
                return
            }
            box.activated(box.currentIndex)
            if (entry.custom && entry.custom.value !== "") {
                box.currentIndex = box.count - 1
                box.activated(box.currentIndex)
                setButton.clicked()
            }
        }
        Connections {
            target: choiceRow.w
            function onSynced() { choiceRow.sync() }
            function onSelfTestNow() { choiceRow.selfTest() }
        }
        Component.onCompleted: sync()

        RowLayout {
            Layout.fillWidth: true
            spacing: 8
            Label {
                text: choiceRow.entry ? choiceRow.entry.name + ":" : ""
                Layout.preferredWidth: 190
                wrapMode: Text.WordWrap
            }
            ComboBox {
                id: box
                property string listText: ""
                Layout.fillWidth: true
                textRole: "text"
                valueRole: "value"
                enabled: !choiceRow.lockedOut
                // The wheel scrolls the window, also over a list. (KDE's
                // style would change the setting.)
                wheelEnabled: false
                onActivated: index => {
                    if (currentValue === choiceRow.customMark) {
                        choiceRow.startEditing()
                    } else {
                        choiceRow.editing = false
                        choiceRow.w.send({ choose: choiceRow.entry.key, value: currentValue })
                    }
                }
            }
        }
        RowLayout {
            visible: choiceRow.editing
            // Greyed out with the list (a mistake in the settings file).
            enabled: !choiceRow.lockedOut
            Layout.fillWidth: true
            Layout.leftMargin: 198
            spacing: 8
            TextField {
                id: field
                Layout.fillWidth: true
                onAccepted: setButton.clicked()
            }
            Button {
                id: setButton
                text: "Set"
                onClicked: choiceRow.w.send({ custom: choiceRow.entry.key, text: field.text })
            }
        }
        Note {
            visible: choiceRow.editing
            Layout.leftMargin: 198
            text: choiceRow.entry && choiceRow.entry.custom ? choiceRow.entry.custom.hint : ""
        }
        Problem { text: choiceRow.problem; Layout.leftMargin: 198 }
        Note { text: choiceRow.entry ? choiceRow.entry.description : "" }
        Note { text: choiceRow.entry && choiceRow.entry.hint ? choiceRow.entry.hint : "" }
    }

    // One custom fan command: its name, a field and Set, its description.
    component CommandRow: ColumnLayout {
        id: commandRow
        required property var w
        property var entry: null
        // The value last shown, so the field changes only when the tray's
        // value does, never while you type.
        property string shownValue: ""
        Layout.fillWidth: true
        Layout.topMargin: 6
        spacing: 2

        function sync() {
            if (entry && entry.value !== shownValue) {
                shownValue = entry.value
                field.text = entry.value
            }
        }
        // The tests: Set the command as it is shown.
        function selfTest() {
            if (visible && field.enabled && field.text !== "")
                setButton.clicked()
        }
        Connections {
            target: commandRow.w
            function onSynced() { commandRow.sync() }
            function onSelfTestNow() { commandRow.selfTest() }
        }
        Component.onCompleted: sync()

        Label { text: commandRow.entry ? commandRow.entry.name + ":" : "" }
        RowLayout {
            Layout.fillWidth: true
            spacing: 8
            TextField {
                id: field
                Layout.fillWidth: true
                placeholderText: "not set"
                enabled: !commandRow.w.locked
                onAccepted: setButton.clicked()
            }
            Button {
                id: setButton
                text: "Set"
                enabled: !commandRow.w.locked
                onClicked: commandRow.w.send({ fan_command: commandRow.entry.key, text: field.text })
            }
        }
        Problem { text: commandRow.entry ? commandRow.w.problemFor(commandRow.entry.key) : "" }
        Note { text: commandRow.entry ? commandRow.entry.description : "" }
    }

    // A question before something that cannot be undone, with Cancel.
    component Question: Dialog {
        property alias text: questionText.text
        property alias button: goButton.text
        modal: true
        anchors.centerIn: Overlay.overlay
        width: Math.min(root.width - 40, 480)
        title: "Folding@home tray"
        contentItem: Label {
            id: questionText
            wrapMode: Text.WordWrap
        }
        footer: DialogButtonBox {
            Button {
                id: goButton
                DialogButtonBox.buttonRole: DialogButtonBox.AcceptRole
            }
            Button {
                text: "Cancel"
                DialogButtonBox.buttonRole: DialogButtonBox.RejectRole
            }
        }
    }

    Question {
        id: measureQuestion
        text: root.s ? root.s.fans.measure.warning : ""
        button: "Measure"
        onAccepted: root.send({ action: "measure" })
    }
    Question {
        id: resetQuestion
        text: root.s ? root.s.reset_question : ""
        button: "Reset"
        onAccepted: root.send({ action: "reset" })
    }
    Question {
        id: deleteQuestion
        text: root.s ? root.s.debug_log.question : ""
        button: "Delete"
        onAccepted: root.send({ action: "delete_debug_log" })
    }

    // --- The window ------------------------------------------------------------------

    footer: Pane {
        RowLayout {
            anchors.fill: parent
            spacing: 8
            Button {
                id: openFileButton
                text: "Open settings file"
                onClicked: root.send({ action: "open_settings_file" })
            }
            Button {
                id: resetButton
                text: "Reset to defaults…"
                enabled: root.s !== null
                onClicked: resetQuestion.open()
            }
            Item { Layout.fillWidth: true }
            Button {
                text: "Close"
                onClicked: root.close()
            }
        }
    }

    ScrollView {
        id: scroll
        anchors.fill: parent
        contentWidth: availableWidth

        ColumnLayout {
            id: page
            x: 16
            width: scroll.availableWidth - 32
            spacing: 4

            Label {
                visible: root.s === null
                Layout.topMargin: 16
                text: "Waiting for the tray…"
            }

            // A mistake in the settings file.
            Frame {
                visible: root.locked
                Layout.fillWidth: true
                Layout.topMargin: 12
                ColumnLayout {
                    anchors.left: parent.left
                    anchors.right: parent.right
                    Label {
                        Layout.fillWidth: true
                        wrapMode: Text.WordWrap
                        font.bold: true
                        text: "The settings file has a mistake, so the defaults are in use:"
                    }
                    Problem { text: root.locked ? root.s.file_problem : "" }
                    Note {
                        text: "Fix it with Open settings file (the tray reads it again a second "
                              + "or two after you save it), or use Reset to defaults. Until then "
                              + "only the settings not kept in that file can change."
                    }
                }
            }

            // --- Auto-pause ---
            Heading { visible: root.s !== null; text: "Auto-pause" }
            SwitchRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.auto_pause.switch : null
                lockedOut: root.locked
            }
            Repeater {
                model: root.s ? root.s.auto_pause.numbers.length : 0
                delegate: ChoiceRow {
                    required property int index
                    w: root
                    entry: root.s.auto_pause.numbers[index]
                    lockedOut: root.locked || root.s.auto_pause.unavailable !== null
                }
            }

            // The ignore list
            Name { visible: root.s !== null; text: root.s ? root.s.auto_pause.ignore.name : "" }
            Note { text: root.s ? root.s.auto_pause.ignore.description : "" }
            ColumnLayout {
                id: ignoreSection
                visible: root.s !== null
                Layout.fillWidth: true
                Layout.leftMargin: 12
                enabled: !root.locked && root.s !== null && root.s.auto_pause.unavailable === null
                spacing: 4
                Label {
                    visible: ignoreList.count === 0
                    text: "None yet"
                    opacity: 0.75
                }
                Repeater {
                    id: ignoreList
                    model: root.s ? root.s.auto_pause.ignore.list : []
                    delegate: RowLayout {
                        required property string modelData
                        function remove() { removeButton.clicked() }
                        spacing: 8
                        Label { text: modelData; Layout.preferredWidth: 220 }
                        Button {
                            id: removeButton
                            text: "Remove"
                            onClicked: root.send({ ignore_remove: modelData })
                        }
                    }
                }
                Label {
                    Layout.topMargin: 6
                    text: "Programs using the GPU now:"
                }
                // The number of rows is the model, not the list itself: new
                // percentages (every 2 seconds) would make every row anew, and
                // a click on the old one would get lost. So would another
                // number: rows that are not needed are only hidden.
                Repeater {
                    id: programList
                    model: root.programRows
                    delegate: RowLayout {
                        required property int index
                        visible: index < root.s.auto_pause.ignore.using_gpu.length
                        readonly property var program: root.s.auto_pause.ignore.using_gpu[index]
                                                       || { name: "", text: "" }
                        // The program shown when the button went down: a new
                        // reading may put another one in this row before it
                        // comes up again.
                        property string held: ""
                        function hold() { held = program.name }
                        function chosen() { return held || program.name }
                        spacing: 8
                        Label { text: parent.program.text; Layout.preferredWidth: 220 }
                        Button {
                            text: "Ignore"
                            onPressed: parent.hold()
                            onCanceled: parent.held = ""
                            onClicked: {
                                root.send({ ignore_add: parent.chosen() })
                                parent.held = ""
                            }
                        }
                    }
                }
                Note {
                    text: root.s && root.s.auto_pause.ignore.using_gpu.length === 0
                          ? "None in the last GPU reading (the GPU is read while a work unit "
                            + "folds on it)." : ""
                }
                RowLayout {
                    Layout.topMargin: 6
                    Layout.fillWidth: true
                    spacing: 8
                    TextField {
                        id: addField
                        Layout.fillWidth: true
                        placeholderText: "Program name, e.g. obs*"
                        onAccepted: addButton.clicked()
                    }
                    Button {
                        id: addButton
                        text: "Add"
                        enabled: addField.text.trim() !== ""
                        onClicked: root.send({ ignore_add: addField.text })
                    }
                }
                Note { text: root.s ? root.s.auto_pause.ignore.hint : "" }
                Problem { text: root.problemFor("ignore") }
            }

            // --- Fans ---
            Heading { visible: root.s !== null; text: root.s ? root.s.fans.name : "" }
            Note { text: root.s ? root.s.fans.description : "" }
            // What the fans do now: the tray, the app and the real speed.
            Name { visible: nowList.count > 0; text: "Right now" }
            ColumnLayout {
                visible: nowList.count > 0
                Layout.fillWidth: true
                Layout.leftMargin: 12
                spacing: 2
                Repeater {
                    id: nowList
                    model: root.s ? root.s.fans.now.length : 0
                    delegate: Label {
                        required property int index
                        Layout.fillWidth: true
                        wrapMode: Text.Wrap
                        text: root.s.fans.now[index] || ""
                    }
                }
            }
            ChoiceRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.fans.while_folding : null
                lockedOut: root.locked
            }
            ChoiceRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.fans.after : null
                lockedOut: root.locked
            }
            ChoiceRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.fans.app : null
                lockedOut: root.locked
            }
            Repeater {
                model: root.s ? root.s.fans.app.found : []
                delegate: Note {
                    required property string modelData
                    Layout.leftMargin: 12
                    text: modelData
                }
            }

            // CoolerControl's access token: only with CoolerControl chosen.
            ColumnLayout {
                visible: root.s !== null && root.s.fans.app.token.shown
                Layout.fillWidth: true
                Layout.leftMargin: 12
                spacing: 2
                Name { text: "CoolerControl access token" }
                Note { text: root.s ? root.s.fans.app.token.help : "" }
                Note {
                    text: root.s && root.s.fans.app.token.saved
                          ? "A token is saved. Paste a new one to replace it." : "No token saved yet."
                }
                RowLayout {
                    Layout.fillWidth: true
                    spacing: 8
                    TextField {
                        id: tokenField
                        Layout.fillWidth: true
                        echoMode: TextInput.Password
                        placeholderText: "Access token"
                        onAccepted: tokenButton.clicked()
                    }
                    Button {
                        id: tokenButton
                        text: "Save token"
                        enabled: tokenField.text.trim() !== ""
                        onClicked: {
                            root.send({ coolercontrol_token: tokenField.text })
                            // Not kept in the window once sent.
                            tokenField.text = ""
                        }
                    }
                }
                Problem { text: root.problemFor("coolercontrol_token") }
            }

            // The custom commands: only with Custom commands chosen.
            ColumnLayout {
                visible: root.s !== null && root.s.fans.app.commands.shown
                Layout.fillWidth: true
                Layout.leftMargin: 12
                spacing: 2
                Note { text: root.s ? root.s.fans.app.commands.help : "" }
                Repeater {
                    model: root.s ? root.s.fans.app.commands.list.length : 0
                    delegate: CommandRow {
                        required property int index
                        w: root
                        entry: root.s.fans.app.commands.list[index]
                    }
                }
            }

            // Measuring the fan speeds
            Name { visible: root.s !== null; text: root.s ? root.s.fans.measure.name : "" }
            Note { text: root.s ? root.s.fans.measure.description : "" }
            ColumnLayout {
                visible: root.s !== null
                Layout.fillWidth: true
                Layout.leftMargin: 12
                spacing: 4
                Label {
                    visible: root.s !== null && root.s.fans.measure.table.length === 0
                             && root.s.fans.measure.measuring === null
                    text: "Not measured yet."
                }
                Repeater {
                    model: root.s && root.s.fans.measure.measuring === null
                           ? root.s.fans.measure.table : []
                    delegate: Label {
                        required property string modelData
                        text: modelData
                    }
                }
                // While measuring: how far it got, and Stop.
                RowLayout {
                    visible: root.s !== null && root.s.fans.measure.measuring !== null
                    spacing: 8
                    Label {
                        text: root.s && root.s.fans.measure.measuring ? root.s.fans.measure.measuring : ""
                    }
                    Button {
                        text: "Stop measuring"
                        onClicked: root.send({ action: "stop_measuring" })
                    }
                }
                Button {
                    id: measureButton
                    visible: root.s !== null && root.s.fans.measure.measuring === null
                    text: "Measure now…"
                    enabled: root.s !== null && root.s.fans.measure.cannot === null
                    onClicked: measureQuestion.open()
                }
                Note {
                    text: root.s && root.s.fans.measure.cannot && root.s.fans.measure.measuring === null
                          ? "Cannot measure now: " + root.s.fans.measure.cannot : ""
                }
            }

            // --- General ---
            Heading { visible: root.s !== null; text: "General" }
            SwitchRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.general[0] : null
                lockedOut: root.locked
            }
            SwitchRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.general[1] : null
                lockedOut: root.locked
            }
            RowLayout {
                visible: root.s !== null
                Layout.leftMargin: 28
                spacing: 8
                Button {
                    id: openLogButton
                    text: "Open debug log"
                    enabled: root.s !== null && root.s.debug_log.exists
                    onClicked: root.send({ action: "open_debug_log" })
                }
                Button {
                    id: deleteLogButton
                    text: "Delete debug log…"
                    enabled: root.s !== null && root.s.debug_log.exists
                    onClicked: deleteQuestion.open()
                }
            }
            // These two are not kept in the settings file: they always work.
            SwitchRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.general[2] : null
            }
            SwitchRow {
                visible: root.s !== null
                w: root
                entry: root.s ? root.s.general[3] : null
            }
            Item { implicitHeight: 16 }
        }
    }

    // --- The tray's tests ------------------------------------------------------------
    //
    // Run with "selftest" after the state file, the window does what you
    // would: it chooses every setting as it is shown, types in each value
    // shown under "Custom…", takes the last ignored program out and puts it
    // back, answers Cancel to each question, then Delete to "Delete debug
    // log…". The tray's test (settings_window.rs) then checks that every
    // setting came back unchanged, and that Cancel sent nothing.

    Timer {
        id: selfTestTimer
        interval: 300
        onTriggered: root.runSelfTest()
    }

    function runSelfTest() {
        console.log("FAH-TRAY-SELFTEST start")
        // New percentages must not make the programs' rows anew.
        const row = programList.itemAt(0)
        const news = JSON.parse(lastText)
        for (const program of news.auto_pause.ignore.using_gpu)
            program.text = program.name + " (99%)"
        s = news
        console.log("FAH-TRAY-SELFTEST program rows kept: " + (row === programList.itemAt(0)))
        const fewer = JSON.parse(lastText)
        fewer.auto_pause.ignore.using_gpu = []
        s = fewer
        const hidden = row === programList.itemAt(0) && !row.visible
        s = news
        console.log("FAH-TRAY-SELFTEST program rows hidden, not removed: "
                    + (hidden && row === programList.itemAt(0) && row.visible))
        // Another program in the row while its button is held down.
        const pressed = row.program.name
        row.hold()
        const others = JSON.parse(lastText)
        others.auto_pause.ignore.using_gpu[0] = { name: "other", text: "other (50%)" }
        s = others
        console.log("FAH-TRAY-SELFTEST ignores the program pressed: " + (row.chosen() === pressed))
        s = news
        selfTestNow()
        if (ignoreList.count > 0 && ignoreSection.enabled) {
            const last = ignoreList.itemAt(ignoreList.count - 1)
            const name = last.modelData
            last.remove()
            addField.text = name
            addButton.clicked()
        }
        measureButton.clicked()
        console.log("FAH-TRAY-SELFTEST measure question shown: " + measureQuestion.visible)
        measureQuestion.reject()
        resetButton.clicked()
        console.log("FAH-TRAY-SELFTEST reset question shown: " + resetQuestion.visible)
        resetQuestion.reject()
        deleteLogButton.clicked()
        console.log("FAH-TRAY-SELFTEST delete question shown: " + deleteQuestion.visible
                    + " " + JSON.stringify(deleteQuestion.text))
        deleteQuestion.reject()
        console.log("FAH-TRAY-SELFTEST cancelled")
        deleteLogButton.clicked()
        deleteQuestion.accept()
        openFileButton.clicked()
        openLogButton.clicked()
        console.log("FAH-TRAY-SELFTEST done")
        Qt.quit()
    }
}
