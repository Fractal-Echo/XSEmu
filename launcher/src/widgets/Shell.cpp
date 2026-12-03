#include "Shell.h"

#include "Icon.h"
#include "Text.h"

#include <QHBoxLayout>
#include <QPainter>
#include <QPainterPath>
#include <QVBoxLayout>

namespace {

class Rule : public QWidget {
public:
    Rule()
    {
        setFixedHeight(1);
        setAttribute(Qt::WA_TransparentForMouseEvents);
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        QPainter p(this);
        p.fillRect(rect(), Theme::color(Theme::Role::Divider));
    }
};

}

Panel::Panel(QWidget* parent, int radius)
    : QWidget(parent)
    , m_body(new QVBoxLayout(this))
    , m_radius(radius)
{
    m_body->setContentsMargins(1, 1, 1, 1);
    m_body->setSpacing(0);
    connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
}

QWidget* Panel::rule()
{
    return new Rule;
}

void Panel::paintEvent(QPaintEvent*)
{
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    const QRectF r = QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5);
    p.setPen(QPen(Theme::color(Theme::Role::Border), 1));
    p.setBrush(Theme::color(Theme::Role::Well));
    p.drawRoundedRect(r, m_radius - 0.5, m_radius - 0.5);
}

Shell::Shell(const QString& title, const QString& icon, QWidget* parent)
    : QWidget(parent)
    , m_header(new QWidget)
    , m_headerRow(new QHBoxLayout(m_header))
    , m_icon(new IconView(icon, Theme::Role::Text2, 16))
    , m_title(new ElidedLabel(title, Label::Style::BodyMedium, Theme::Role::Text, Qt::ElideRight))
    , m_panel(new Panel)
    , m_footer(new QWidget)
    , m_footerRow(new QHBoxLayout(m_footer))
    , m_footerIcon(new IconView(QStringLiteral("info"), Theme::Role::Text3, 15))
    , m_footerText(new Label({}, Label::Style::Small, Theme::Role::Text2))
{
    auto* v = new QVBoxLayout(this);
    v->setContentsMargins(1, 0, 1, 1);
    v->setSpacing(0);
    m_header->setFixedHeight(Metrics::ShellStrip);
    m_headerRow->setContentsMargins(15, 0, 11, 0);
    m_headerRow->setSpacing(8);
    m_headerRow->addWidget(m_icon);
    m_headerRow->addWidget(m_title, 1);
    m_headerRow->addStretch(0);
    m_icon->setVisible(!icon.isEmpty());
    v->addWidget(m_header);
    v->addWidget(m_panel, 1);
    m_footer->setMinimumHeight(Metrics::ShellStrip);
    m_footerRow->setContentsMargins(15, 10, 11, 10);
    m_footerRow->setSpacing(8);
    m_footerRow->addWidget(m_footerIcon, 0, Qt::AlignTop);
    m_footerText->setWordWrap(true);
    m_footerRow->addWidget(m_footerText, 1, Qt::AlignVCenter);
    m_footer->hide();
    v->addWidget(m_footer);
    connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
}

void Shell::setTitle(const QString& title) { m_title->setFullText(title); }

void Shell::setIcon(const QString& icon, Theme::Role role)
{
    m_icon->setIcon(icon);
    m_icon->setRole(role);
    m_icon->setVisible(!icon.isEmpty());
}

QWidget* Shell::iconView() const { return m_icon; }

void Shell::addHeaderWidget(QWidget* w)
{
    m_headerRow->addWidget(w, 0, Qt::AlignVCenter);
}

void Shell::addHeaderLeading(QWidget* w)
{
    m_headerRow->insertWidget(0, w, 0, Qt::AlignVCenter);
}

void Shell::addHeaderAfterTitle(QWidget* w)
{
    m_headerRow->insertWidget(m_headerRow->indexOf(m_title) + 1, w, 0, Qt::AlignVCenter);
}

void Shell::setHeaderVisible(bool on)
{
    m_header->setVisible(on);
    layout()->setContentsMargins(1, on ? 0 : 1, 1, 1);
}

QVBoxLayout* Shell::body() const { return m_panel->body(); }

void Shell::setFooter(const QString& text, const QString& icon)
{
    m_footerText->setText(text);
    m_footerIcon->setIcon(icon);
    m_footerIcon->setVisible(!icon.isEmpty());
    m_footer->setVisible(!text.isEmpty());
}

void Shell::addFooterWidget(QWidget* w)
{
    ++m_footerWidgets;
    m_footerRow->addWidget(w, 0, Qt::AlignVCenter);
}

void Shell::paintEvent(QPaintEvent*)
{
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    QPainterPath frame;
    frame.addRoundedRect(QRectF(rect()), Metrics::ShellRadius, Metrics::ShellRadius);
    p.fillPath(frame, Theme::color(Theme::Role::Surface));
}
