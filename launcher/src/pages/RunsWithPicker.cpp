#include "RunsWithPicker.h"

#include "RunnerUi.h"
#include "app/Services.h"
#include "core/HardwareInfo.h"
#include "core/LaunchConfig.h"
#include "widgets/Badge.h"
#include "widgets/Button.h"
#include "widgets/Card.h"
#include "widgets/Icon.h"
#include "widgets/Motion.h"
#include "widgets/Text.h"

#include <QEvent>
#include <QFontMetrics>
#include <QHBoxLayout>
#include <QKeyEvent>
#include <QMouseEvent>
#include <QPainter>
#include <QScrollArea>
#include <QStyle>
#include <QTimer>
#include <QVBoxLayout>

#include <functional>

namespace {

const QString kPickRunner = QStringLiteral("Pick a runner");

// How a runner shows on this PC, in the picker's words.
QString pickerLine(Services& s, const RunnerSpec& spec)
{
    using S = RunnerManager::State;
    const RunnerManager::Status st = s.runners.status(spec.id);
    const QString shows = spec.speaksCoreProtocol() ? QStringLiteral("embeds the game in this window") : QStringLiteral("opens its own window");
    QString line;
    switch (st.state) {
    case S::BuiltIn: line = QStringLiteral("Built in \u00B7 %1").arg(shows); break;
    case S::Installed: line = QStringLiteral("Installed \u00B7 %1 \u00B7 its own shader cache").arg(shows); break;
    case S::UpdateAvailable: line = QStringLiteral("Installed, update available \u00B7 %1").arg(shows); break;
    case S::Installing: line = QStringLiteral("Installing now \u00B7 %1").arg(shows); break;
    case S::Uninstalling: line = QStringLiteral("Uninstalling now"); break;
    case S::Moving: line = QStringLiteral("Moving to a new folder \u00B7 %1").arg(shows); break;
    case S::NotInstalled:
        line = spec.install == RunnerSpec::Install::BuildFromSource ? QStringLiteral("Not installed \u00B7 builds from source on this PC")
                                                                    : QStringLiteral("Not installed \u00B7 downloads the pinned release");
        break;
    case S::Failed: line = QStringLiteral("The last install failed"); break;
    case S::Missing: line = QStringLiteral("Not found \u00B7 its folder is gone"); break;
    case S::Unavailable:
        line = !spec.replacedBy.isEmpty() ? QStringLiteral("Replaced by %1").arg((Runners::find(spec.replacedBy) ? Runners::find(spec.replacedBy)->name : spec.replacedBy))
               : spec.windowsOnly         ? QStringLiteral("Runs on Windows only")
                                          : QStringLiteral("Not available on this PC");
        break;
    }
    if (spec.pinsConsole())
        line += QStringLiteral(" \u00B7 %1 only").arg(LaunchConfig::consoleLabel(spec.consoleOnly));
    return line;
}

QWidget* runnerIcon(const RunnerSpec& spec, int size)
{
    if (spec.shipsWithLauncher())
        return new BrandMark(size);
    auto* tile = new Card(Card::Kind::Sunken, Metrics::RadiusMd);
    tile->setShadow(false);
    tile->setFixedSize(size, size);
    auto* l = new QVBoxLayout(tile);
    l->setContentsMargins(0, 0, 0, 0);
    l->addWidget(new IconView(QStringLiteral("runner"), Theme::Role::Text2, size / 2), 0, Qt::AlignCenter);
    return tile;
}

// One runner in the picker; the chosen one has the accent wash and a check.
class RunnerRow : public QWidget {
public:
    RunnerRow(Services& s, const RunnerSpec& spec, bool chosen, bool isDefault, bool recommended, std::function<void()> onPick,
              std::function<void()> onInstall, const QString& disambiguator = {})
        : m_chosen(chosen)
        , m_onPick(std::move(onPick))
    {
        using S = RunnerManager::State;
        setObjectName(QStringLiteral("runsWith-") + spec.id);
        const RunnerManager::Status st = s.runners.status(spec.id);
        m_pickable = s.runners.isRunnable(spec.id);
        setCursor(m_pickable ? Qt::PointingHandCursor : Qt::ArrowCursor);
        auto* h = new QHBoxLayout(this);
        h->setContentsMargins(12, 10, 12, 10);
        h->setSpacing(12);
        h->addWidget(runnerIcon(spec, 30), 0, Qt::AlignTop);
        auto* mid = new QVBoxLayout;
        mid->setSpacing(4);
        auto* title = new QHBoxLayout;
        title->setSpacing(8);
        title->addWidget(new Label(spec.name, Label::Style::SmallStrong));
        if (isDefault)
            title->addWidget(new Label(QStringLiteral("Default"), Label::Style::Caption, Theme::Role::Text3));
        if (Badge* b = RunnerUi::vendorBadge(spec))
            title->addWidget(b);
        title->addStretch(1);
        mid->addLayout(title);
        if (spec.custom && !spec.summary.isEmpty()) {
            // Same name and description as another custom runner: name the source too.
            const QString aboutText =
                disambiguator.isEmpty() ? spec.summary : QStringLiteral("%1 (%2)").arg(spec.summary, disambiguator);
            auto* about = new Label(aboutText, Label::Style::Small, Theme::Role::Text);
            about->setObjectName(QStringLiteral("runsWithDescription-") + spec.id);
            about->setWordWrap(true);
            if (!disambiguator.isEmpty())
                about->setToolTip(aboutText);
            mid->addWidget(about);
        }
        auto* precache = new Badge;
        precache->setObjectName(QStringLiteral("runnerPrecache"));
        RunnerUi::updatePrecacheBadge(precache, spec, s.settings.xsemuWarmup());
        mid->addWidget(precache, 0, Qt::AlignLeft);
        if (recommended) {
            auto* rec = new Badge(RunnerUi::recommendedBadge(RunnerUi::recommendation(s)), Theme::Tone::Accent);
            rec->setIcon(QStringLiteral("check"));
            auto* rl = new QHBoxLayout;
            rl->addWidget(rec);
            rl->addStretch(1);
            mid->addLayout(rl);
        }
        auto* line = new Label(pickerLine(s, spec), Label::Style::Caption, Theme::Role::Text2);
        line->setWordWrap(true);
        mid->addWidget(line);
        h->addLayout(mid, 1);
        if (chosen)
            h->addWidget(new IconView(QStringLiteral("check"), Theme::Role::Accent, 14), 0, Qt::AlignVCenter);
        if (st.state == S::NotInstalled || st.state == S::Failed) {
            auto* install = new Button(st.state == S::Failed ? QStringLiteral("Try again") : QStringLiteral("Install"), Button::Variant::Secondary,
                                       Button::Size::Tiny, QStringLiteral("download"));
            install->setObjectName(QStringLiteral("runsWithInstall-") + spec.id);
            QObject::connect(install, &Button::clicked, this, std::move(onInstall));
            h->addWidget(install, 0, Qt::AlignVCenter);
        }
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        if (!m_chosen && !(m_hover && m_pickable))
            return;
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(Qt::NoPen);
        p.setBrush(m_chosen ? Theme::color(Theme::Role::AccentSoft) : Theme::color(Theme::Role::Hover));
        p.drawRoundedRect(QRectF(rect()), Metrics::RadiusLg, Metrics::RadiusLg);
    }
    void enterEvent(QEnterEvent*) override { m_hover = true; update(); }
    void leaveEvent(QEvent*) override { m_hover = false; update(); }
    void mouseReleaseEvent(QMouseEvent* e) override
    {
        if (e->button() == Qt::LeftButton && m_pickable && rect().contains(e->position().toPoint()))
            m_onPick();
    }

private:
    bool m_chosen;
    bool m_pickable = false;
    bool m_hover = false;
    std::function<void()> m_onPick;
};

// The picker: a card under the selector over a transparent layer that closes it on any click outside.
class RunsWithPopover : public QWidget {
public:
    RunsWithPopover(QWidget* window, QWidget* anchor)
        : QWidget(window)
        , m_anchor(anchor)
        , m_card(new Card(Card::Kind::Surface, Metrics::RadiusXl))
    {
        setObjectName(QStringLiteral("runsWithPicker"));
        setAttribute(Qt::WA_DeleteOnClose);
        setFocusPolicy(Qt::StrongFocus);
        m_card->setParent(this);
        m_card->setObjectName(QStringLiteral("runsWithCard"));
        window->installEventFilter(this);
        anchor->installEventFilter(this);
    }
    Card* card() const { return m_card; }

    void open(QScrollArea* list)
    {
        m_list = list;
        place();
        show();
        raise();
        setFocus();
    }

protected:
    bool eventFilter(QObject* o, QEvent* e) override
    {
        if (o == m_anchor && e->type() == QEvent::Hide)
            close();
        else if (m_list && ((o == parentWidget() && e->type() == QEvent::Resize)
                            || (o == m_anchor && (e->type() == QEvent::Move || e->type() == QEvent::Resize))))
            place();
        return QWidget::eventFilter(o, e);
    }
    void mousePressEvent(QMouseEvent* e) override
    {
        if (!m_card->geometry().contains(e->position().toPoint()))
            close();
    }
    void keyPressEvent(QKeyEvent* e) override
    {
        if (e->key() == Qt::Key_Escape)
            close();
        else
            QWidget::keyPressEvent(e);
    }

private:
    void place()
    {
        setGeometry(parentWidget()->rect());
        const QRect bounds = rect().marginsRemoved(QMargins(8, 8, 8, 8));
        if (bounds.isEmpty())
            return;
        const QRect anchor(m_anchor->mapTo(parentWidget(), QPoint()), m_anchor->size());
        const QLayout* layout = m_card->layout();
        const auto insets = layout->contentsMargins();
        const int gutter = m_list->style()->pixelMetric(QStyle::PM_ScrollBarExtent, nullptr, m_list);
        const int padding = insets.left() + insets.right() + gutter;
        const int cardWidth = qMin(bounds.width(), qMax(460, m_list->widget()->minimumSizeHint().width() + padding));
        const int listHeight = m_list->widget()->heightForWidth(cardWidth - padding);
        const int chrome = (layout->hasHeightForWidth() ? layout->totalHeightForWidth(cardWidth) : m_card->sizeHint().height())
                           - m_list->sizeHint().height();
        const int wanted = chrome + (listHeight >= 0 ? listHeight : m_list->widget()->sizeHint().height());
        const int below = qBound(bounds.top(), anchor.bottom() + 1 + 6, bounds.bottom() + 1);
        const int above = qBound(bounds.top(), anchor.top() - 6, bounds.bottom() + 1);
        const int belowRoom = bounds.bottom() + 1 - below;
        const int aboveRoom = above - bounds.top();
        const bool openAbove = wanted > belowRoom && aboveRoom > belowRoom;
        const int room = openAbove ? aboveRoom : belowRoom;
        const bool overlap = room < m_card->minimumSizeHint().height();
        const int cardHeight = qMin(wanted, overlap ? bounds.height() : room);
        const int aligned = anchor.center().x() < rect().center().x() ? anchor.left() : anchor.right() + 1 - cardWidth;
        const int x = qBound(bounds.left(), aligned, bounds.right() + 1 - cardWidth);
        const int y = overlap ? qBound(bounds.top(), below, bounds.bottom() + 1 - cardHeight)
                              : openAbove ? above - cardHeight : below;
        m_card->setGeometry(x, y, cardWidth, cardHeight);
    }

    QWidget* m_anchor;
    Card* m_card;
    QScrollArea* m_list = nullptr;
};

}

RunsWithSelector::RunsWithSelector(Services& services, QWidget* parent)
    : QWidget(parent)
    , m_s(services)
    , m_hoverT(new Tween(this))
{
    setObjectName(QStringLiteral("runsWith"));
    setCursor(Qt::PointingHandCursor);
    setSizePolicy(QSizePolicy::Fixed, QSizePolicy::Fixed);
    connect(&m_s.settings, &AppSettings::changed, this, [this] { updateGeometry(); update(); });
    connect(&m_s.runners, &RunnerManager::changed, this, [this] { update(); });
    connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
}

void RunsWithSelector::setGame(const Game& game)
{
    m_game = game;
    updateGeometry();
    update();
}

QString RunsWithSelector::runnerId() const
{
    return m_s.runners.runnerFor(m_s.settings, m_game.titleId());
}

QString RunsWithSelector::trailing() const
{
    const QString id = runnerId();
    return !id.isEmpty() && id == m_s.runners.defaultRunner(m_s.settings) ? QStringLiteral("Default") : QString();
}

QSize RunsWithSelector::minimumSizeHint() const
{
    // narrow enough for the smallest window: "Runs with", the icon, an elided name and the chevron
    const int label = QFontMetrics(Theme::font(13)).horizontalAdvance(QStringLiteral("Runs with"));
    return {label + 8 + 8 + 16 + 6 + 60 + 8 + 12 + 10, 28};
}

QSize RunsWithSelector::sizeHint() const
{
    const RunnerSpec* spec = m_s.runners.spec(runnerId());
    const int label = QFontMetrics(Theme::font(13)).horizontalAdvance(QStringLiteral("Runs with"));
    const int name = QFontMetrics(Theme::font(14, 600)).horizontalAdvance(spec ? spec->name : kPickRunner);
    const QString tail = trailing();
    const int tailW = tail.isEmpty() ? 0 : 6 + QFontMetrics(Theme::font(12)).horizontalAdvance(tail);
    // the name and the "Default" tail end 8 px before the chevron, so neither runs under it; the
    // extra 4 px keeps the last glyph and the tail off the elide threshold at the hint width
    return {label + 8 + 8 + 16 + 6 + name + tailW + 8 + 12 + 10 + 4, 28};
}

// The runner's glyph colour: the GPU vendor it is built for, else the quiet text colour.
static QColor vendorColor(const RunnerSpec& spec)
{
    switch (spec.recommendFor) {
    case RunnerSpec::Vendor::Nvidia: return QColor(0x76, 0xB9, 0x00);
    case RunnerSpec::Vendor::Amd: return QColor(0xED, 0x4B, 0x4B);
    case RunnerSpec::Vendor::Any: break;
    }
    return Theme::color(Theme::Role::Text2);
}

void RunsWithSelector::paintEvent(QPaintEvent*)
{
    const RunnerSpec* spec = m_s.runners.spec(runnerId());
    const QString title = spec ? spec->name : kPickRunner;
    const Palette& c = Theme::instance().palette();
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    if (!isEnabled())
        p.setOpacity(Metrics::DisabledOpacity);
    p.setFont(Theme::font(13));
    p.setPen(c.text3);
    const int label = p.fontMetrics().horizontalAdvance(QStringLiteral("Runs with"));
    p.drawText(QRect(0, 0, label, height()), Qt::AlignVCenter | Qt::AlignLeft, QStringLiteral("Runs with"));

    const qreal h = isEnabled() ? m_hoverT->value() : 0;
    const QRectF box(label + 8.5, 0.5, width() - label - 9, height() - 1);
    p.setPen(QPen(Motion::mix(c.borderStrong, Motion::mix(c.borderStrong, c.text3, 0.3), h), 1));
    p.setBrush(Motion::mix(c.hover, c.raised, h));
    p.drawRoundedRect(box, Metrics::RadiusLg, Metrics::RadiusLg);

    int x = int(box.left()) + 8;
    const QRect icon(x, (height() - 16) / 2, 16, 16);
    if (spec && spec->shipsWithLauncher())
        p.drawPixmap(icon, Icon::appMark(16, devicePixelRatioF()));
    else
        Icon::paint(p, QRectF(icon), QStringLiteral("runner-bold"), spec ? vendorColor(*spec) : c.warning, 15);
    x += 22;
    p.setFont(Theme::font(14, 600));
    p.setPen(!spec ? c.warning : Theme::instance().isDark() ? QColor(Qt::white) : c.text);
    const int chevronLeft = int(box.right()) - 22;
    const QString tail = trailing();
    const int tailW = tail.isEmpty() ? 0 : 6 + QFontMetrics(Theme::font(12)).horizontalAdvance(tail);
    const int room = chevronLeft - 8 - x; // the name and the tail end 8 px before the chevron
    const int name = p.fontMetrics().horizontalAdvance(title);
    if (name + tailW > room) {
        p.drawText(QRect(x, 0, qMax(0, room), height()), Qt::AlignVCenter | Qt::AlignLeft,
                   p.fontMetrics().elidedText(title, Qt::ElideRight, qMax(0, room)));
    } else {
        p.drawText(QRect(x, 0, name + 1, height()), Qt::AlignVCenter | Qt::AlignLeft, title);
        if (!tail.isEmpty()) {
            x += name + 6;
            p.setFont(Theme::font(12));
            p.setPen(c.text3);
            const int w = p.fontMetrics().horizontalAdvance(tail);
            p.drawText(QRect(x, 0, w + 1, height()), Qt::AlignVCenter | Qt::AlignLeft, tail);
        }
    }
    Icon::paint(p, QRectF(box.right() - 22, (height() - 12) / 2.0, 12, 12), QStringLiteral("chevron-down"), c.text2, 12);
}

void RunsWithSelector::mouseReleaseEvent(QMouseEvent* e)
{
    if (e->button() == Qt::LeftButton && rect().contains(e->position().toPoint()))
        openPicker();
}

void RunsWithSelector::enterEvent(QEnterEvent*)
{
    m_hover = true;
    m_hoverT->to(1);
}

void RunsWithSelector::leaveEvent(QEvent*)
{
    m_hover = false;
    m_hoverT->to(0);
}

void RunsWithSelector::openPicker()
{
    if (!m_game.isValid() || !isEnabled())
        return;
    QWidget* win = window();
    auto* pop = new RunsWithPopover(win, this);
    auto* v = new QVBoxLayout(pop->card());
    v->setContentsMargins(6, 14, 6, 10);
    v->setSpacing(2);

    auto* head = new QHBoxLayout;
    head->setContentsMargins(12, 0, 12, 6);
    head->addWidget(new Label(QStringLiteral("Runs with"), Label::Style::Caps, Theme::Role::Text3));
    head->addStretch(1);
    head->addWidget(new IconView(QStringLiteral("chip"), Theme::Role::Text3, 12));
    auto* gpu = new Label(QStringLiteral("Your GPU: %1").arg(m_s.hardware.gpuLabel()), Label::Style::Caption, Theme::Role::Text3);
    gpu->setFixedWidth(qMin(300, gpu->sizeHint().width()));
    gpu->setWordWrap(true);
    head->addWidget(gpu);
    v->addLayout(head);

    auto* scroll = new QScrollArea;
    scroll->setFrameShape(QFrame::NoFrame);
    scroll->setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    scroll->setWidgetResizable(true);
    auto* content = new QWidget;
    auto* rows = new QVBoxLayout(content);
    rows->setContentsMargins(0, 0, 0, 0);
    rows->setSpacing(2);
    scroll->setWidget(content);
    v->addWidget(scroll, 1);

    const QString chosen = runnerId();
    const QString def = m_s.runners.defaultRunner(m_s.settings);
    const QString recommended = RunnerUi::recommendation(m_s).runnerId;
    const QString titleId = m_game.titleId();
    const QList<const RunnerSpec*> order = RunnerUi::displayOrder(m_s);
    for (const RunnerSpec* runner : order) {
        const RunnerSpec& spec = *runner;
        const QString id = spec.id;
        auto pick = [this, pop, id, titleId, def] {
            if (id == def && def == m_s.settings.defaultRunner())
                m_s.settings.clearGameOverride(titleId, QStringLiteral("runner"));
            else
                m_s.settings.setGameOverride(titleId, QStringLiteral("runner"), id);
            pop->close();
        };
        auto install = [this, pop, win, id] {
            pop->close();
            RunnerUi::confirmInstall(win, m_s, id);
        };
        rows->addWidget(new RunnerRow(m_s, spec, id == chosen, id == def, !spec.shipsWithLauncher() && id == recommended, pick, install,
                                      RunnerUi::disambiguator(spec, order)));
    }

    auto* rule = new QFrame;
    rule->setFixedHeight(1);
    rule->setStyleSheet(QStringLiteral("background: %1;").arg(Theme::color(Theme::Role::Border).name(QColor::HexArgb)));
    v->addSpacing(6);
    v->addWidget(rule);
    auto* foot = new QHBoxLayout;
    foot->setContentsMargins(12, 6, 6, 0);
    auto* applies = new Label(QStringLiteral("Applies to %1 only.").arg(m_game.title()), Label::Style::Caption, Theme::Role::Text3);
    applies->setWordWrap(true);
    foot->addWidget(applies, 1);
    auto* manage = new Button(QStringLiteral("Manage runners"), Button::Variant::Link, Button::Size::Tiny);
    manage->setObjectName(QStringLiteral("manageRunners"));
    connect(manage, &Button::clicked, this, [this, pop] {
        pop->close();
        emit manageRunners();
    });
    foot->addWidget(manage);
    v->addLayout(foot);
    // an install that starts or ends elsewhere while the picker is open: show the rows as they are now
    connect(&m_s.runners, &RunnerManager::stateChanged, pop, [this, pop] {
        if (!pop->isVisible())
            return; // closed already, by an earlier change in the same burst
        pop->close();
        QTimer::singleShot(0, this, &RunsWithSelector::openPicker);
    });
    pop->open(scroll);
}
