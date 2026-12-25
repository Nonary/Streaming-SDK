#pragma once

#include <QCoreApplication>
#include <QHash>
#include <QKeyEvent>
#include <QPointer>
#include <QVariant>
#include <QVector>
#include <QWindow>
#include <utility>

namespace StreamingQt::LauncherInput {
// Positions, not the letters printed by a device or chosen by its driver.
enum Button { South, East, West, North, Up, Down, Left, Right, L, R, Count };
constexpr unsigned bit(Button button) { return 1u << button; }
struct Sample {
  unsigned id;
  const char *family;
  unsigned buttons;
};

class PadRouter {
public:
  void update(QWindow *window, const QVector<Sample> &samples, bool enabled) {
    static const char *const names[] = {"south", "east", "west", "north", "up",
                                       "down", "left", "right", "l", "r"};
    unsigned pressed = 0;
    const char *family = nullptr;
    QHash<unsigned, unsigned> next;
    for (const auto &sample : samples) {
      if (enabled && wasEnabled && !pressed && held.contains(sample.id)) {
        pressed = sample.buttons & ~held.value(sample.id);
        family = sample.family;
      }
      next.insert(sample.id, sample.buttons);
    }
    held = std::move(next);
    wasEnabled = enabled;
    if (!window || !pressed)
      return;

    // One action per report. Never carry a physical release into a different
    // control (for example, the keyboard opened by a text field's Confirm).
    for (int i = 0; i < Count; ++i) {
      if (!(pressed & (1u << i)))
        continue;
      QVariant key;
      QMetaObject::invokeMethod(window, "routePadButton", Q_RETURN_ARG(QVariant, key),
                                Q_ARG(QVariant, QVariant(QString::fromLatin1(family))),
                                Q_ARG(QVariant, QVariant(QString::fromLatin1(names[i]))));
      if (int code = key.toInt()) {
        auto quickFocus = window->property("activeFocusItem").value<QObject *>();
        QPointer<QObject> origin(quickFocus);
        QKeyEvent press(QEvent::KeyPress, code, Qt::NoModifier);
        QCoreApplication::sendEvent(window, &press);
        if (origin && origin == window->property("activeFocusItem").value<QObject *>()) {
          QKeyEvent release(QEvent::KeyRelease, code, Qt::NoModifier);
          QCoreApplication::sendEvent(window, &release);
        }
      }
      break;
    }
  }

private:
  QHash<unsigned, unsigned> held;
  bool wasEnabled = false;
};

inline const char *physicalMethod(QEvent *event) {
  switch (event->type()) {
  case QEvent::ShortcutOverride:
  case QEvent::KeyPress:
    return "keyboard";
  case QEvent::MouseMove:
  case QEvent::MouseButtonPress:
  case QEvent::MouseButtonDblClick:
    return static_cast<QMouseEvent *>(event)->source() == Qt::MouseEventNotSynthesized
               ? "mouse" : nullptr;
  case QEvent::Wheel:
    return "mouse";
  case QEvent::TouchBegin:
    return "touch";
  default:
    return nullptr;
  }
}
} // namespace StreamingQt::LauncherInput
