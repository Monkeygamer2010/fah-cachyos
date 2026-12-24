// The schedule editor: one form for adding and editing a schedule, and a
// short form for "Fold until…".
//
// The tray (editor.rs) runs this with Qt's own `qml6` program, in KDE's
// desktop style, so it looks like the rest of Plasma and needs nothing but
// the qt6-declarative package. The tray passes everything the form needs as
// JSON after "--" on the command line. When you press Save, the form prints
// the schedule as JSON on one line starting with FAH-TRAY-RESULT and quits;
// Cancel (or closing the window) quits without printing anything. The tray
// checks the result again before using it.

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

ApplicationWindow {
    id: root
    visible: true
    width: 600
    height: Math.min(Math.max(form.implicitHeight + footerRow.implicitHeight + 48, 320), 800)
    minimumWidth: 520
    minimumHeight: 320
    title: input.title + " – Folding@home"

    // --- What the tray sent -------------------------------------------------

    readonly property var input: {
        const args = Qt.application.arguments
        const at = args.indexOf("--")
        return JSON.parse(at >= 0 && at + 1 < args.length ? args[at + 1] : "{}")
    }
    readonly property bool untilMode: input.mode === "until"
    readonly property var dayKeys: ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
    readonly property var dayNames: ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
    readonly property int nowMinute: parseTime(input.now)

    // The wheel scrolls the form, also over a list. (KDE's style would
    // change the choice.)
    component PickList: ComboBox { wheelEnabled: false }

    // --- What is being edited -------------------------------------------------

    // Bumped on every change, so the checks below are worked out again.
    property int revision: 0
    property var days: dayKeys.map(key => (input.schedule.days || []).indexOf(key) >= 0)
    property bool once: input.schedule.date !== null && input.schedule.date !== undefined
    property int untilEnd: roundUp(nowMinute + 120)

    // --- Fans -------------------------------------------------------------------

    // The schedule's fan choice: "general", "max", "leave", "6000 rpm", "70%".
    readonly property string fansKey: input.schedule.fans || "general"
    // A speed is chosen in percent where RPM cannot be read (or where the
    // schedule already has a level in percent).
    readonly property bool fansInPercent: fansKey.endsWith("%")
                                          || (!fansKey.endsWith("rpm") && input.fans.percent)
    function fansChoice() {
        if (fansKey === "general" || fansKey === "max" || fansKey === "leave")
            return fansKey
        return "speed"
    }
    // The speed or level the schedule has now (0 for none).
    readonly property int savedSpeed: isNaN(parseInt(fansKey)) ? 0 : parseInt(fansKey)
    function fansValue() {
        if (savedSpeed > 0)
            return savedSpeed
        return fansInPercent ? 70 : Math.min(5000, input.fans.top || 5000)
    }
    function fansResult() {
        const choice = fansBox.currentValue
        if (choice !== "speed")
            return choice
        return fansInPercent ? speedBox.value + "%" : speedBox.value + " rpm"
    }

    ListModel {
        id: windowModel
        Component.onCompleted: {
            for (const window of input.schedule.windows)
                append({ start: parseTime(window.start), end: parseTime(window.end) })
        }
    }

    // --- Times -----------------------------------------------------------------

    function pad(number) { return (number < 10 ? "0" : "") + number }
    function parseTime(text) {
        const parts = text.split(":")
        return parseInt(parts[0]) * 60 + parseInt(parts[1])
    }
    function fileTime(minutes) { return pad(Math.floor(minutes / 60)) + ":" + pad(minutes % 60) }
    // 12- or 24-hour, as the tray's language setting says.
    function showTime(minutes) {
        const hour = Math.floor(minutes / 60)
        if (!input.clock)
            return fileTime(minutes)
        const word = hour < 12 ? input.clock.am : input.clock.pm
        return (hour % 12 === 0 ? 12 : hour % 12) + ":" + pad(minutes % 60) + " " + word
    }
    function roundUp(minutes) { return (Math.ceil(minutes / 15) * 15) % 1440 }
    // A window's length; an end at or before the start is on the next day.
    function length(start, end) { return end > start ? end - start : 1440 - start + end }
    function lengthText(start, end) {
        const minutes = length(start, end)
        const hours = Math.floor(minutes / 60)
        let text = hours > 0 ? hours + (hours === 1 ? " hour" : " hours") : ""
        if (minutes % 60 > 0)
            text += (text ? " " : "") + (minutes % 60) + " min"
        return end <= start ? text + ", ends the next day" : text
    }

    // Every quarter of an hour, plus any other time the schedule already has.
    readonly property var times: {
        const values = []
        for (let minute = 0; minute < 1440; minute += 15)
            values.push(minute)
        for (const window of input.schedule.windows) {
            for (const minute of [parseTime(window.start), parseTime(window.end)])
                if (values.indexOf(minute) < 0)
                    values.push(minute)
        }
        values.sort((a, b) => a - b)
        return values.map(minute => ({ value: minute, text: showTime(minute) }))
    }

    // --- Checks ------------------------------------------------------------------

    function chosenDays() {
        if (once)
            return [input.dates[dateBox.currentIndex].weekday]
        const chosen = []
        days.forEach((on, index) => { if (on) chosen.push(index) })
        return chosen
    }
    function windowList() {
        const list = []
        for (let i = 0; i < windowModel.count; i++)
            list.push({ start: windowModel.get(i).start, end: windowModel.get(i).end })
        return list
    }
    // The stretches of the week (in minutes from Monday 00:00) a schedule
    // folds in. A window that runs past Sunday midnight goes on on Monday.
    function stretches(dayIndexes, windows) {
        const week = 7 * 1440
        const result = []
        for (const day of dayIndexes) {
            for (const window of windows) {
                const start = day * 1440 + window.start
                const end = start + length(window.start, window.end)
                if (end <= week) {
                    result.push([start, end])
                } else {
                    result.push([start, week])
                    result.push([0, end - week])
                }
            }
        }
        return result
    }
    function overlap(a, b) { return a.some(x => b.some(y => x[0] < y[1] && y[0] < x[1])) }

    // What stops Save, in words; empty when the form can be saved.
    readonly property string problem: {
        revision
        if (untilMode)
            return untilEnd === nowMinute ? "Choose a time other than now." : ""
        if (!once && days.indexOf(true) < 0)
            return "Choose at least one day."
        return ""
    }

    // Things worth knowing that do not stop Save.
    readonly property var warnings: {
        revision
        if (untilMode || problem)
            return []
        const found = []
        const windows = windowList()
        const dayIndexes = chosenDays()
        for (let i = 0; i < windows.length; i++) {
            for (let j = i + 1; j < windows.length; j++) {
                if (overlap(stretches(dayIndexes, [windows[i]]), stretches(dayIndexes, [windows[j]])))
                    found.push("Windows " + (i + 1) + " and " + (j + 1) + " overlap: folding goes on until the later one ends.")
            }
        }
        const date = once ? input.dates[dateBox.currentIndex].key : null
        for (const other of input.others) {
            if (date && other.date && other.date !== date)
                continue
            const otherDays = other.date ? [other.weekday] : other.days.map(key => dayKeys.indexOf(key))
            const otherWindows = other.windows.map(w => ({ start: parseTime(w.start), end: parseTime(w.end) }))
            if (overlap(stretches(dayIndexes, windows), stretches(otherDays, otherWindows)))
                found.push("Overlaps with “" + other.name + "”: folding goes on until the later window ends, and that window's end action is used.")
        }
        if (once && date === input.today && windows.every(w => w.end > w.start && w.end <= nowMinute))
            found.push("This time has already passed today.")
        return found
    }

    // The name to use if none was typed: the days, or the date.
    function defaultName() {
        if (once)
            return input.dates[dateBox.currentIndex].short
        const chosen = days
        const count = chosen.filter(on => on).length
        const weekdays = chosen.slice(0, 5).every(on => on)
        const weekend = chosen[5] && chosen[6]
        if (count === 7) return "Every day"
        if (weekdays && count === 5) return "Weekdays"
        if (weekend && count === 2) return "Weekends"
        return dayNames.filter((name, index) => chosen[index]).join(", ")
    }

    function save() {
        if (problem)
            return
        const cause = causeBox.currentValue
        const endAction = finishButton.checked ? "finish" : "pause"
        let schedule
        if (untilMode) {
            schedule = {
                name: "Fold until " + showTime(untilEnd),
                on: true,
                days: [],
                date: input.today,
                windows: [{ start: fileTime(nowMinute), end: fileTime(untilEnd) }],
                end_action: endAction,
                cause: cause,
                fans: fansResult()
            }
        } else {
            schedule = {
                name: nameField.text.trim() || defaultName(),
                on: onBox.checked,
                days: once ? [] : dayKeys.filter((key, index) => days[index]),
                date: once ? input.dates[dateBox.currentIndex].key : null,
                windows: windowList().map(w => ({ start: fileTime(w.start), end: fileTime(w.end) })),
                end_action: endAction,
                cause: cause,
                fans: fansResult()
            }
        }
        console.log("FAH-TRAY-RESULT " + JSON.stringify(schedule))
        Qt.quit()
    }

    Shortcut {
        sequence: "Escape"
        onActivated: Qt.quit()
    }

    // --- The form ------------------------------------------------------------------

    ScrollView {
        id: scroll
        anchors.fill: parent
        anchors.bottomMargin: footerRow.implicitHeight + 24
        contentWidth: availableWidth

        ColumnLayout {
            id: form
            width: scroll.availableWidth
            spacing: 10

            Item { implicitHeight: 4 }

            // Name
            RowLayout {
                visible: !untilMode
                Layout.leftMargin: 16
                Layout.rightMargin: 16
                Label { text: "Name:" }
                TextField {
                    id: nameField
                    Layout.fillWidth: true
                    text: input.schedule.name
                    placeholderText: "Optional, e.g. “" + defaultName() + "”"
                }
            }

            // "Fold until…"
            Label {
                visible: untilMode
                Layout.leftMargin: 16
                Layout.rightMargin: 16
                Layout.fillWidth: true
                wrapMode: Text.WordWrap
                text: "Fold from now (" + showTime(nowMinute) + ") until:"
                font.bold: true
            }
            RowLayout {
                visible: untilMode
                Layout.leftMargin: 32
                PickList {
                    id: untilBox
                    model: times
                    textRole: "text"
                    valueRole: "value"
                    Component.onCompleted: currentIndex = indexOfValue(untilEnd)
                    onActivated: { untilEnd = currentValue; revision++ }
                }
                Label {
                    text: untilEnd <= nowMinute ? "tomorrow (" + lengthText(nowMinute, untilEnd).split(",")[0] + ")"
                                                : "today (" + lengthText(nowMinute, untilEnd) + ")"
                    opacity: 0.7
                }
            }

            // When
            Label {
                visible: !untilMode
                text: "When"
                font.bold: true
                Layout.leftMargin: 16
                Layout.topMargin: 6
            }
            ButtonGroup { id: whenGroup }
            RadioButton {
                visible: !untilMode
                Layout.leftMargin: 24
                text: "Repeat on these days:"
                checked: !once
                ButtonGroup.group: whenGroup
                onToggled: { once = !checked; revision++ }
            }
            Flow {
                visible: !untilMode
                Layout.leftMargin: 48
                Layout.rightMargin: 16
                Layout.fillWidth: true
                spacing: 4
                enabled: !once
                Repeater {
                    model: 7
                    CheckBox {
                        required property int index
                        text: dayNames[index]
                        checked: days[index]
                        onToggled: {
                            const changed = days.slice()
                            changed[index] = checked
                            days = changed
                            revision++
                        }
                    }
                }
            }
            RowLayout {
                visible: !untilMode
                Layout.leftMargin: 48
                enabled: !once
                spacing: 6
                Button {
                    text: "Every day"
                    onClicked: { days = [true, true, true, true, true, true, true]; revision++ }
                }
                Button {
                    text: "Weekdays"
                    onClicked: { days = [true, true, true, true, true, false, false]; revision++ }
                }
                Button {
                    text: "Weekends"
                    onClicked: { days = [false, false, false, false, false, true, true]; revision++ }
                }
            }
            RowLayout {
                visible: !untilMode
                Layout.leftMargin: 24
                RadioButton {
                    text: "Once, on:"
                    checked: once
                    ButtonGroup.group: whenGroup
                    onToggled: { once = checked; revision++ }
                }
                PickList {
                    id: dateBox
                    enabled: once
                    model: input.dates
                    textRole: "text"
                    valueRole: "key"
                    implicitContentWidthPolicy: ComboBox.WidestText
                    Component.onCompleted: {
                        const at = indexOfValue(input.schedule.date)
                        currentIndex = at >= 0 ? at : 0
                    }
                    onActivated: revision++
                }
            }

            // Folding windows
            Label {
                visible: !untilMode
                text: "Fold at these times"
                font.bold: true
                Layout.leftMargin: 16
                Layout.topMargin: 6
            }
            Repeater {
                model: untilMode ? 0 : windowModel
                RowLayout {
                    id: windowRow
                    required property int index
                    required property int start
                    required property int end
                    Layout.leftMargin: 24
                    Layout.rightMargin: 16
                    spacing: 6
                    PickList {
                        model: times
                        textRole: "text"
                        valueRole: "value"
                        Accessible.name: "Window " + (windowRow.index + 1) + " starts at"
                        Component.onCompleted: currentIndex = indexOfValue(windowRow.start)
                        onActivated: { windowModel.setProperty(windowRow.index, "start", currentValue); revision++ }
                    }
                    Label { text: "to" }
                    PickList {
                        model: times
                        textRole: "text"
                        valueRole: "value"
                        Accessible.name: "Window " + (windowRow.index + 1) + " ends at"
                        Component.onCompleted: currentIndex = indexOfValue(windowRow.end)
                        onActivated: { windowModel.setProperty(windowRow.index, "end", currentValue); revision++ }
                    }
                    Label {
                        text: lengthText(windowRow.start, windowRow.end)
                        opacity: 0.7
                        Layout.fillWidth: true
                        elide: Text.ElideRight
                    }
                    Button {
                        text: "Remove"
                        visible: windowModel.count > 1
                        onClicked: { windowModel.remove(windowRow.index); revision++ }
                    }
                }
            }
            Button {
                visible: !untilMode
                Layout.leftMargin: 24
                text: "Add another time"
                onClicked: {
                    const last = windowModel.get(windowModel.count - 1)
                    const start = last ? last.end : 18 * 60
                    windowModel.append({ start: start, end: (start + 120) % 1440 })
                    revision++
                }
            }

            // When a window ends
            Label {
                text: untilMode ? "Then" : "When a window ends"
                font.bold: true
                Layout.leftMargin: 16
                Layout.topMargin: 6
            }
            ButtonGroup { id: endGroup }
            RadioButton {
                id: finishButton
                Layout.leftMargin: 24
                text: "Finish: the work unit in progress is the last, then folding stops"
                checked: input.schedule.end_action !== "pause"
                ButtonGroup.group: endGroup
            }
            RadioButton {
                Layout.leftMargin: 24
                text: "Pause: folding stops at once; the work unit waits"
                checked: input.schedule.end_action === "pause"
                ButtonGroup.group: endGroup
            }

            // Cause
            Label {
                text: "Cause"
                font.bold: true
                Layout.leftMargin: 16
                Layout.topMargin: 6
            }
            PickList {
                id: causeBox
                Layout.leftMargin: 24
                model: input.causes
                textRole: "text"
                valueRole: "key"
                implicitContentWidthPolicy: ComboBox.WidestText
                Component.onCompleted: {
                    const at = indexOfValue(input.schedule.cause)
                    currentIndex = at >= 0 ? at : 0
                }
            }
            Label {
                Layout.leftMargin: 24
                Layout.rightMargin: 16
                Layout.fillWidth: true
                wrapMode: Text.WordWrap
                opacity: 0.7
                text: "A cause applies from the next work unit. It is one setting for the "
                      + "whole computer, the same as in Web Control; when the window ends, it "
                      + "goes back to what it was, unless you changed it meanwhile."
            }

            // Fans
            Label {
                text: "Fans"
                font.bold: true
                Layout.leftMargin: 16
                Layout.topMargin: 6
            }
            RowLayout {
                Layout.leftMargin: 24
                spacing: 8
                PickList {
                    id: fansBox
                    model: [
                        { key: "general", text: "Use the general setting (" + input.fans.general + ")" },
                        { key: "max", text: "Max" },
                        { key: "speed", text: fansInPercent ? "This level:" : "This speed:" },
                        { key: "leave", text: "Don't change the fans" }
                    ]
                    textRole: "text"
                    valueRole: "key"
                    implicitContentWidthPolicy: ComboBox.WidestText
                    Component.onCompleted: currentIndex = Math.max(0, indexOfValue(fansChoice()))
                }
                SpinBox {
                    id: speedBox
                    visible: fansBox.currentValue === "speed"
                    editable: true
                    wheelEnabled: false
                    from: fansInPercent ? 1 : 500
                    // Up to the measured top speed, or the speed the schedule
                    // has already (saving it unchanged must not lower it).
                    to: fansInPercent ? 100 : Math.max(500, input.fans.top || 20000, savedSpeed)
                    stepSize: fansInPercent ? 5 : 100
                    value: fansValue()
                }
                Label {
                    visible: speedBox.visible
                    text: fansInPercent ? "%" : "RPM"
                }
            }
            Label {
                Layout.leftMargin: 24
                Layout.rightMargin: 16
                Layout.fillWidth: true
                wrapMode: Text.WordWrap
                opacity: 0.7
                text: "The fans go up while the window folds and back at its end time, even "
                      + "when Finish keeps folding past it. Never on battery. A speed is for "
                      + "both fans; a fan that cannot spin that fast runs at its own top speed."
                      + (input.fans.top ? "" : (fansInPercent
                          ? " The fan speeds cannot be read here, so a level is in percent."
                          : " Measure the fan speeds (Settings… → Fans) to reach speeds exactly."))
            }

            CheckBox {
                id: onBox
                visible: !untilMode && input.mode === "edit"
                Layout.leftMargin: 16
                Layout.topMargin: 6
                text: "This schedule is on"
                checked: input.schedule.on
            }

            // Warnings and problems
            Repeater {
                model: warnings
                Label {
                    required property string modelData
                    Layout.leftMargin: 16
                    Layout.rightMargin: 16
                    Layout.fillWidth: true
                    wrapMode: Text.WordWrap
                    text: "⚠ " + modelData
                }
            }
            Label {
                visible: problem !== ""
                Layout.leftMargin: 16
                Layout.rightMargin: 16
                Layout.fillWidth: true
                wrapMode: Text.WordWrap
                text: problem
                color: "#da4453"
            }
            Item { implicitHeight: 4 }
        }
    }

    RowLayout {
        id: footerRow
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        anchors.margins: 12
        spacing: 8
        Button {
            text: "Cancel"
            onClicked: Qt.quit()
        }
        Button {
            text: untilMode ? "Start folding" : "Save"
            highlighted: true
            enabled: problem === ""
            onClicked: save()
        }
    }
}
