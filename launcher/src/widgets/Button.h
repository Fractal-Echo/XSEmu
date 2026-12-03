#pragma once

#include "theme/Theme.h"

#include <QAbstractButton>

class Tween;

// The design's buttons (Components: Buttons). 36 px for page actions, 32 px in rows and bars,
// 26 px for inline ghost links. A checkable Ghost button shows the sunken fill while checked (the
// overlay toggle in the game bar).
//   auto* play = new Button(QStringLiteral("Play"), Button::Variant::Primary, Button::Size::Large, QStringLiteral("play"));
class Button : public QAbstractButton {
    Q_OBJECT
public:
    enum class Variant {
        Primary,         // accent fill, white semibold text
        Secondary,       // surface with a strong border
        Danger,          // danger fill
        DangerSecondary, // surface with a strong border, danger text and icon ("Stop game" in banners)
        Ghost,           // no fill, text-2; hover fill
        Link,            // accent text, no fill
        OnArt,           // translucent dark fill for buttons over cover/hero art ("Details")
        DangerGhost,     // no fill, danger text and icon ("Stop" in the game bar)
        Soft,            // accent-soft fill, accent text ("Resume" in the game bar while paused)
    };
    enum class Size { Large = 36, Small = 32, Tiny = 26 };
    enum class Attachment { None, Left, Right };

    explicit Button(const QString& text = {}, Variant variant = Variant::Secondary, Size size = Size::Large,
                    const QString& icon = {}, QWidget* parent = nullptr);

    void setVariant(Variant v);
    void setButtonSize(Size s);
    void setIconName(const QString& icon);
    // Icon only, without losing the text: a bar that has to stay on one line gives up its labels for
    // their icons and gets them back when there is room. The label becomes the tooltip while hidden.
    void setCompact(bool compact);
    bool isCompact() const { return m_compact; }
    void setAttachment(Attachment attachment);
    Variant variant() const { return m_variant; }

    QSize sizeHint() const override;
    QSize minimumSizeHint() const override { return sizeHint(); }

protected:
    void paintEvent(QPaintEvent*) override;
    void enterEvent(QEnterEvent*) override;
    void leaveEvent(QEvent*) override;
    void changeEvent(QEvent*) override;
    void focusInEvent(QFocusEvent*) override;
    void focusOutEvent(QFocusEvent*) override;

private:
    QString label() const { return m_compact ? QString() : text(); }
    QFont textFont() const;
    int iconSize() const { return m_size == Size::Large ? 16 : 15; }
    int padLeft() const;
    int padRight() const;

    Variant m_variant;
    Size m_size;
    QString m_icon;
    bool m_compact = false;
    Attachment m_attachment = Attachment::None;
    bool m_hover = false;
    Tween* m_hoverT;
    Tween* m_pressT;
    bool m_focusRing = false; // keyboard focus only; a click or the window's first focus shows no ring
};
