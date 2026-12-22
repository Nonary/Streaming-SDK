import QtQuick

// Assign a new array for each snapshot. Missing values break the line.
Canvas {
    id: chart
    required property Theme theme
    required property var samples
    property string tone: "accent"
    property int limit: 180
    readonly property color ink: theme.tone(tone)
    implicitWidth: 240
    implicitHeight: 72
    Accessible.role: Accessible.Graphic
    onSamplesChanged: requestPaint()
    onInkChanged: requestPaint()
    onLimitChanged: requestPaint()
    onWidthChanged: requestPaint()
    onHeightChanged: requestPaint()
    onPaint: {
        const ctx = getContext("2d")
        ctx.reset()
        const points = samples.slice(-Math.max(2, Math.min(1024, limit)))
        const numbers = points.filter(v => Number.isFinite(v))
        if (!numbers.length) return
        const low = Math.min(...numbers), high = Math.max(...numbers)
        ctx.strokeStyle = ink
        ctx.lineWidth = 2.5
        ctx.lineJoin = "round"
        ctx.lineCap = "round"
        ctx.beginPath()
        let gap = true
        for (let i = 0; i < points.length; ++i) {
            if (!Number.isFinite(points[i])) { gap = true; continue }
            const x = points.length === 1 ? width / 2 : 2 + (width - 4) * i / (points.length - 1)
            const y = high === low ? height / 2 : 4 + (height - 8) * (high - points[i]) / (high - low)
            if (gap) ctx.moveTo(x, y)
            ctx.lineTo(x, y)
            gap = false
        }
        ctx.stroke()
    }
}
