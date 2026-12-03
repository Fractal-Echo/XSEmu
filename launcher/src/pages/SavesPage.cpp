#include "SavesPage.h"

#include "PageScaffold.h"
#include "RunnerUi.h"
#include "app/Services.h"
#include "core/Format.h"
#include "core/Paths.h"
#include "core/SaveArchive.h"
#include "core/SaveImport.h"
#include "pages/settings/SettingsKit.h"
#include "widgets/Badge.h"
#include "widgets/Button.h"
#include "widgets/Icon.h"
#include "widgets/Motion.h"
#include "widgets/Shell.h"
#include "widgets/Dialog.h"
#include "widgets/InfoNote.h"
#include "widgets/PageHeader.h"
#include "widgets/ProgressBlock.h"
#include "widgets/Text.h"

#include <QApplication>
#include <QComboBox>
#include <QDir>
#include <QFileDialog>
#include <QHBoxLayout>
#include <QLocale>
#include <QPainter>
#include <QPainterPath>
#include <QPointer>
#include <QThreadPool>
#include <QVBoxLayout>

#include <utility>

namespace {

QString when(const QDateTime& time)
{
    return time.isValid() ? QLocale().toString(time.toLocalTime(), QLocale::ShortFormat) : QStringLiteral("Time unknown");
}

Label* wrapped(const QString& text, Label::Style style = Label::Style::Small, Theme::Role role = Theme::Role::Text2)
{
    auto* label = new Label(text, style, role);
    label->setWordWrap(true);
    return label;
}

// One row of a runner's panel: a glyph tile, a title over a muted line, and trailing buttons. The
// row warms on hover.
class SaveRow : public QWidget {
public:
    SaveRow(const QString& icon, const QString& title, const QString& line)
        : m_hover(new Tween(this))
        , m_row(new QHBoxLayout(this))
    {
        setAttribute(Qt::WA_Hover);
        m_row->setContentsMargins(16, 12, 16, 12);
        m_row->setSpacing(12);
        auto* tile = new IconView(icon, Theme::Role::Text2, 16);
        tile->setFixedSize(16, 16);
        auto* box = new QWidget;
        box->setFixedSize(34, 34);
        auto* bl = new QHBoxLayout(box);
        bl->setContentsMargins(9, 9, 9, 9);
        bl->addWidget(tile);
        box->setObjectName(QStringLiteral("tile"));
        m_tile = box;
        m_row->addWidget(box);
        auto* text = new QVBoxLayout;
        text->setSpacing(2);
        text->addWidget(wrapped(title, Label::Style::SmallStrong, Theme::Role::Text));
        if (!line.isEmpty())
            text->addWidget(wrapped(line, Label::Style::Caption, Theme::Role::Text3));
        m_row->addLayout(text, 1);
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }
    void addButton(QWidget* w) { m_row->addWidget(w, 0, Qt::AlignVCenter); }

protected:
    void enterEvent(QEnterEvent*) override { m_hover->to(1); }
    void leaveEvent(QEvent*) override { m_hover->to(0); }
    void paintEvent(QPaintEvent*) override
    {
        const Palette& c = Theme::instance().palette();
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        if (m_hover->value() > 0) {
            QColor fill = c.hover;
            fill.setAlphaF(fill.alphaF() * m_hover->value());
            QPainterPath area;
            area.addRect(rect());
            for (QWidget* w = parentWidget(); w; w = w->parentWidget()) {
                if (auto* panel = qobject_cast<Panel*>(w)) {
                    QPainterPath corners;
                    corners.addRoundedRect(QRectF(QRect(mapFrom(panel, QPoint(0, 0)), panel->size())).adjusted(1, 1, -1, -1), panel->radius() - 1, panel->radius() - 1);
                    area = area.intersected(corners);
                    break;
                }
            }
            p.fillPath(area, fill);
        }
        p.setPen(QPen(c.border, 1));
        p.setBrush(Motion::mix(c.surface, c.raised, m_hover->value()));
        p.drawRoundedRect(QRectF(m_tile->geometry()).adjusted(0.5, 0.5, -0.5, -0.5), 9, 9);
    }

private:
    Tween* m_hover;
    QHBoxLayout* m_row;
    QWidget* m_tile = nullptr;
};

QString installedGameVersion(const Library& library, const SaveTransfer::Title& title)
{
    QString version;
    for (const Game& game : library.games()) {
        if (game.titleId() != title.package || game.version.isEmpty())
            continue;
        if (!version.isEmpty() && version != game.version)
            return {};
        version = game.version;
    }
    return version;
}

}

SavesPage::SavesPage(Services& services, QWidget* parent)
    : QWidget(parent)
    , m_s(services)
    , m_rows(new QVBoxLayout)
    , m_inventory(new QWidget)
    , m_rescan(new Button(QStringLiteral("Refresh"), Button::Variant::Secondary, Button::Size::Small, QStringLiteral("refresh")))
    , m_import(new Button(QStringLiteral("Import saves…"), Button::Variant::Primary, Button::Size::Small))
    , m_idleNote(wrapped({}, Label::Style::Small))
    , m_progress(new ProgressBlock)
{
    setObjectName(QStringLiteral("savesPage"));
    m_import->setObjectName(QStringLiteral("importSaves"));
    m_progress->setObjectName(QStringLiteral("saveOperation"));
    m_progress->setActionText({});
    auto page = makePageScaffold(this, QStringLiteral("Saves"));
    m_header = page.header;
    m_game = SettingsKit::dropdown({}, {}, 240);
    m_game->setObjectName(QStringLiteral("savesGame"));
    page.header->addAction(m_game);
    syncTitles();
    connect(&m_s.library, &Library::gamesChanged, this, [this] {
        syncTitles();
        if (isVisible())
            refresh();
    });
    connect(m_game, qOverload<int>(&QComboBox::currentIndexChanged), this, [this](int index) {
        if (index < 0 || index >= m_titles.size())
            return;
        m_title = m_titles.at(index);
        m_inventory->setEnabled(false); // the rows shown are the last title's until the new scan lands
        refresh();
    });
    page.header->addAction(m_rescan);
    page.header->addAction(m_import);
    page.content->addWidget(new InfoNote(QStringLiteral("Saves are grouped by runner. Export a slot to share a ZIP or transfer it to another runner. "
                                                       "A matching target slot is backed up first. The launcher can’t read mission, completion or playtime from these saves.")));
    page.content->addWidget(m_idleNote);
    page.content->addWidget(m_progress);
    m_idleNote->hide();
    m_progress->hide();
    m_inventory->setLayout(m_rows);
    m_rows->setContentsMargins(0, 0, 0, 0);
    m_rows->setSpacing(16);
    page.content->addWidget(m_inventory);
    page.content->addStretch();

    connect(m_rescan, &Button::clicked, this, &SavesPage::refresh);
    connect(m_import, &Button::clicked, this, &SavesPage::chooseImportSource);
    connect(&m_s.settings, &AppSettings::changed, this, [this](const QString& key) {
        if (isVisible() && (key == QLatin1String(AppSettings::Key::GameOverrides) || key == QLatin1String(AppSettings::Key::RunProfile)
                            || key == QLatin1String(AppSettings::Key::RunnerLocations) || key == QLatin1String(AppSettings::Key::RunnersFolder)))
            refresh();
    });
    connect(&m_s.runners, &RunnerManager::relocated, this, [this] {
        if (isVisible())
            refresh();
    });
    connect(&m_s.gate, &ProcessGate::changed, this, [this] {
        const bool blocked = !m_s.gate.isFree() && m_s.gate.owner() != ProcessGate::Owner::Saves;
        const bool external = m_s.gate.lastExternal().busy();
        m_idleNote->setText(blocked || external ? QStringLiteral("Close the game or stop warm-up before working with saves.") : QString());
        m_idleNote->setVisible(blocked || external);
    });
}

QString SavesPage::runnerName(const QString& id) const
{
    const RunnerSpec* spec = m_s.runners.spec(id);
    // Custom runners can share a name and a description; the source tells them apart.
    if (spec)
        return RunnerUi::displayName(*spec, m_s.runners.specs());
    const QString retired = SaveTransfer::retiredName(id);
    return retired.isEmpty() ? id : retired;
}

void SavesPage::syncTitles()
{
    m_titles = SaveTransfer::titles(m_s.library.games());
    qsizetype index = m_titles.isEmpty() ? -1 : 0;
    for (qsizetype i = 0; m_title && i < m_titles.size(); ++i) {
        if (m_titles.at(i).package == m_title->package)
            index = i;
    }
    m_title = index < 0 ? std::nullopt : std::optional<SaveTransfer::Title>(m_titles.at(index));
    {
        const QSignalBlocker block(m_game);
        m_game->clear();
        for (const SaveTransfer::Title& title : m_titles)
            m_game->addItem(title.name, title.package);
        m_game->setCurrentIndex(int(index));
    }
    m_game->setVisible(m_titles.size() > 1);
    m_import->setEnabled(m_title.has_value() && !m_busy);
    m_header->setSubtitle(m_title && m_titles.size() == 1 ? m_title->name : QStringLiteral("Saves for each runner, with backups and transfers"));
}

void SavesPage::showEvent(QShowEvent* event)
{
    QWidget::showEvent(event);
    refresh();
}

void SavesPage::refresh()
{
    if (m_scanning || m_busy) {
        m_rescanPending = true;
        return;
    }
    if (!m_title) {
        render({});
        return;
    }
    m_scanning = true;
    m_rescan->setEnabled(false);
    const QPointer<SavesPage> self = this;
    const QString appData = Paths::launcherDataDir();
    const auto retired = SaveTransfer::retiredTargets(*m_title, m_s.settings, m_s.runners.specs());
    const auto targets = SaveTransfer::targets(*m_title, m_s.settings, m_s.runners.specs()) + retired;
    QThreadPool::globalInstance()->start([self, appData, targets, retiredCount = retired.size(), package = m_title->package] {
        QList<Inventory> inventory;
        for (qsizetype i = 0; i < targets.size(); ++i) {
            const auto& target = targets[i];
            Inventory runner;
            runner.target = target;
            if (target.format) {
                runner.entries = SaveStore::list(target.root, *target.format, &runner.warning);
                // a retired Core is a source only: no backup is ever restored into it
                if (i < targets.size() - retiredCount)
                    runner.backups = SaveTransfer::backups(target, appData);
            }
            inventory.append(std::move(runner));
        }
        QMetaObject::invokeMethod(qApp, [self, package, inventory = std::move(inventory)] {
            if (!self)
                return;
            self->m_scanning = false;
            self->m_rescan->setEnabled(!self->m_busy);
            // a scan of another title, or one a later change made stale, is never shown: its rows
            // would pair one title's slots with another title's destinations
            if (std::exchange(self->m_rescanPending, false) || !self->m_title || self->m_title->package != package) {
                self->refresh();
                return;
            }
            self->render(inventory);
            self->m_inventory->setEnabled(!self->m_busy);
        });
    });
}

void SavesPage::render(const QList<Inventory>& inventory)
{
    while (QLayoutItem* item = m_rows->takeAt(0)) {
        delete item->widget();
        delete item;
    }
    if (!m_title) {
        auto* empty = wrapped(QStringLiteral("No game in the library names its title id in its MicrosoftGame.config, so there are no save folders to look in. "
                                             "Add a game folder on the Library page."));
        empty->setObjectName(QStringLiteral("savesNoGame"));
        m_rows->addWidget(empty);
        return;
    }
    for (const Inventory& runner : inventory) {
        const auto& target = runner.target;
        const qsizetype count = runner.entries.size();
        auto* card = new Shell(runnerName(target.runner), count > 0 ? QStringLiteral("runner-bold") : QStringLiteral("runner"));
        card->setObjectName(QStringLiteral("saveRunner-") + target.runner);
        card->addHeaderWidget(new Badge(!target.format ? QStringLiteral("Unverified") : count == 1 ? QStringLiteral("1 save")
                                        : QStringLiteral("%1 saves").arg(count),
                                        !target.format ? Theme::Tone::Warning : count > 0 ? Theme::Tone::Success : Theme::Tone::Neutral, Badge::Kind::Chip));
        if (const RunnerSpec* spec = m_s.runners.spec(target.runner)) {
            if (Badge* vendor = RunnerUi::vendorBadge(*spec))
                card->addHeaderWidget(vendor);
        }
        QVBoxLayout* layout = card->body();
        const SaveTransfer::Title title = *m_title;
        const QString game = title.name;
        bool first = true;
        const auto add = [&](QWidget* w) {
            if (!std::exchange(first, false))
                layout->addWidget(Panel::rule());
            layout->addWidget(w);
        };
        const auto note = [&](const QString& text, Theme::Role role) {
            auto* label = wrapped(text, Label::Style::Small, role);
            label->setContentsMargins(16, 14, 16, 14);
            add(label);
        };
        const bool retired = !m_s.runners.spec(target.runner) && !SaveTransfer::retiredName(target.runner).isEmpty();
        if (retired)
            note(QStringLiteral("This launcher no longer runs this Core. Its saves stay where they are; transfer them to a runner to keep playing."), Theme::Role::Text2);
        if (!target.format)
            note(QStringLiteral("Saves and transfers for %1 aren’t verified for this runner yet.").arg(game.isEmpty() ? QStringLiteral("this game") : game), Theme::Role::Text2);
        else if (count == 0 && runner.warning.isEmpty())
            note(QStringLiteral("No saves in this runner’s save folder yet. They show up here after you play with it."), Theme::Role::Text3);
        if (!runner.warning.isEmpty())
            note(runner.warning, Theme::Role::Warning);
        for (const SaveStore::Entry& entry : runner.entries) {
            auto* row = new SaveRow(QStringLiteral("save"), entry.display.isEmpty() ? entry.name : entry.display,
                                    QStringLiteral("Slot %1  ·  %2  ·  %3").arg(entry.name, when(entry.modified), Format::bytes(entry.bytes)));
            auto* transfer = new Button(QStringLiteral("Transfer…"), Button::Variant::Secondary, Button::Size::Tiny, QStringLiteral("refresh"));
            auto* exportButton = new Button(QStringLiteral("Share ZIP…"), Button::Variant::Ghost, Button::Size::Tiny, QStringLiteral("external"));
            transfer->setObjectName(QStringLiteral("transferSave-") + target.runner + QLatin1Char('-') + entry.name);
            exportButton->setObjectName(QStringLiteral("exportSave-") + target.runner + QLatin1Char('-') + entry.name);
            row->addButton(transfer);
            row->addButton(exportButton);
            add(row);
            connect(exportButton, &Button::clicked, this, [this, title, target, entry] { exportZip(title, target, entry); });
            connect(transfer, &Button::clicked, this, [this, title, target, entry] {
                chooseTarget(title, QStringLiteral("Transfer save"), QStringLiteral("Copy slot %1 from %2. The source stays as it is.")
                             .arg(entry.name, this->runnerName(target.runner)), target.runner, [this, target, entry](SaveTransfer::Target dest) {
                    const QString appData = Paths::launcherDataDir();
                    runJob(QStringLiteral("Transferring save"), QStringLiteral("Transferred to %1.").arg(this->runnerName(dest.runner)),
                           {target.runner, dest.runner}, [target, entry, dest, appData](const Saves::Progress& progress) {
                        QString error;
                        const auto snapshot = SaveStore::read(target.root, *target.format, entry.name, &error);
                        if (snapshot)
                            SaveTransfer::install(dest, *snapshot, appData, progress, &error);
                        return error;
                    });
                });
            });
        }
        for (const auto& backup : runner.backups) {
            auto* row = new SaveRow(QStringLiteral("clock"), backup.slot.isEmpty() ? QStringLiteral("Backup") : QStringLiteral("Backup of slot %1").arg(backup.slot),
                                    QStringLiteral("Made %1, before a save replaced it").arg(when(backup.modified)));
            auto* restore = new Button(QStringLiteral("Restore"), Button::Variant::Secondary, Button::Size::Tiny);
            restore->setObjectName(QStringLiteral("restoreSave-") + target.runner);
            row->addButton(restore);
            add(row);
            connect(restore, &Button::clicked, this, [this, target, backup] {
                const QString appData = Paths::launcherDataDir();
                runJob(QStringLiteral("Restoring backup"), QStringLiteral("Restored backup to %1.").arg(this->runnerName(target.runner)),
                       {target.runner}, [target, backup, appData](const Saves::Progress& progress) {
                    QString error;
                    SaveTransfer::restore(target, backup, appData, progress, &error);
                    return error;
                });
            });
        }
        m_rows->addWidget(card);
    }
}

void SavesPage::exportZip(const SaveTransfer::Title& title, const SaveTransfer::Target& source, const SaveStore::Entry& entry)
{
    QString path = QFileDialog::getSaveFileName(window(), QStringLiteral("Share a save as ZIP"),
                                                QDir::home().filePath(QStringLiteral("XSEmu-save.zip")), QStringLiteral("ZIP archives (*.zip)"));
    if (path.isEmpty())
        return;
    if (!path.endsWith(QLatin1String(".zip"), Qt::CaseInsensitive))
        path += QStringLiteral(".zip");
    const QString version = installedGameVersion(m_s.library, title);
    runJob(QStringLiteral("Creating share ZIP"), QStringLiteral("ZIP saved. Share the file only with people you trust."),
           {source.runner}, [source, entry, path, version](const Saves::Progress& progress) {
        QString error;
        const auto snapshot = SaveStore::read(source.root, *source.format, entry.name, &error);
        if (snapshot)
            SaveArchive::write(path, {source.runner, version, *snapshot}, progress, &error);
        return error;
    });
}

void SavesPage::chooseImportSource()
{
    auto* dialog = new Dialog(window(), 480);
    dialog->setTitle(QStringLiteral("Import saves"));
    dialog->body()->addWidget(wrapped(QStringLiteral("Choose a save ZIP or folder from XSEmu, a community-runtime runner, or Xbox connected storage. The launcher detects the format and leaves the source untouched.")));
    auto* cancel = new Button(QStringLiteral("Cancel"), Button::Variant::Secondary);
    auto* folder = new Button(QStringLiteral("Choose folder…"), Button::Variant::Secondary);
    auto* zip = new Button(QStringLiteral("Choose ZIP…"), Button::Variant::Primary);
    dialog->addButton(cancel);
    dialog->addButton(folder);
    dialog->addButton(zip);
    connect(cancel, &Button::clicked, dialog, &Dialog::dismiss);
    connect(folder, &Button::clicked, this, [this, dialog] {
        dialog->dismiss();
        importSaves(true);
    });
    connect(zip, &Button::clicked, this, [this, dialog] {
        dialog->dismiss();
        importSaves(false);
    });
    dialog->open();
}

void SavesPage::importSaves(bool folder)
{
    const QString path = folder ? QFileDialog::getExistingDirectory(window(), QStringLiteral("Choose a save folder"))
                                : QFileDialog::getOpenFileName(window(), QStringLiteral("Choose a save ZIP"), {}, QStringLiteral("ZIP archives (*.zip)"));
    if (path.isEmpty())
        return;
    if (!m_title)
        return;
    chooseTarget(*m_title, QStringLiteral("Import saves"), QStringLiteral("Choose which runner gets the save slots found in this source."), {},
                 [this, path](SaveTransfer::Target target) {
        const QString appData = Paths::launcherDataDir();
        runJob(QStringLiteral("Reading saves"), QStringLiteral("Imported to %1.").arg(this->runnerName(target.runner)),
               {target.runner}, [target, path, appData](const Saves::Progress& progress) {
            QString error;
            const auto saves = SaveImport::read(path, progress, &error);
            if (!saves)
                return error;
            qsizetype imported = 0;
            for (const auto& save : *saves) {
                if (!SaveTransfer::install(target, save, appData, {}, &error))
                    return imported == 0 ? error : QStringLiteral("Import stopped after %1 of %2 slots: %3").arg(imported).arg(saves->size()).arg(error);
                ++imported;
            }
            return QString();
        });
    });
}

void SavesPage::chooseTarget(const SaveTransfer::Title& game, const QString& title, const QString& description, const QString& excludedRunner,
                             std::function<void(SaveTransfer::Target)> choose)
{
    auto* dialog = new Dialog(window(), 480);
    dialog->setTitle(title);
    dialog->body()->addWidget(wrapped(description));
    QList<SaveTransfer::Target> destinations;
    QList<QPair<QString, QVariant>> names;
    for (const auto& target : SaveTransfer::targets(game, m_s.settings, m_s.runners.specs())) {
        if (target.format && target.runner != excludedRunner) {
            destinations.append(target);
            names.append({this->runnerName(target.runner), target.runner});
        }
    }
    auto* combo = SettingsKit::dropdown(names, names.value(0).second, 240);
    combo->setObjectName(QStringLiteral("saveDestination"));
    {
        // The popup does not ellipsize long rows on its own, so cap them here;
        // the full name stays in the tooltip. 560 px fits the usual popup.
        const QFontMetrics fm(combo->font());
        for (int i = 0; i < combo->count(); ++i) {
            const QString full = combo->itemText(i);
            const QString short_ = fm.elidedText(full, Qt::ElideRight, 560);
            if (short_ != full) {
                combo->setItemText(i, short_);
                combo->setItemData(i, full, Qt::ToolTipRole);
            }
        }
    }
    dialog->body()->addWidget(combo);
    dialog->body()->addWidget(new InfoNote(QStringLiteral("If the runner has a matching slot, the launcher verifies a backup before replacing it.")));
    auto* cancel = new Button(QStringLiteral("Cancel"), Button::Variant::Secondary);
    auto* apply = new Button(QStringLiteral("Continue"), Button::Variant::Primary);
    apply->setObjectName(QStringLiteral("continueSaveOperation"));
    apply->setEnabled(!destinations.isEmpty());
    dialog->addButton(cancel);
    dialog->addButton(apply);
    connect(cancel, &Button::clicked, dialog, &Dialog::dismiss);
    connect(apply, &Button::clicked, dialog, [dialog, combo, destinations, choose = std::move(choose)] {
        const int index = combo->currentIndex();
        if (index < 0 || index >= destinations.size())
            return;
        const auto destination = destinations.at(index);
        dialog->dismiss();
        choose(destination);
    });
    dialog->open();
}

void SavesPage::runJob(const QString& title, const QString& success, const QStringList& involved, Job job)
{
    if (m_busy)
        return;
    QString why = m_s.gate.blockedReason(ProcessGate::Action::LaunchGame);
    for (const QString& runner : involved) {
        if (!why.isEmpty())
            break;
        why = m_s.runners.busyReason(runner);
    }
    m_progress->setTitle(title);
    m_progress->setNote({});
    m_progress->show();
    if (!why.isEmpty() || !m_s.gate.acquire(ProcessGate::Owner::Saves, title, {})) {
        m_progress->setState(ProgressBlock::State::Failed);
        m_progress->setFraction(-1);
        m_progress->setSubtitle(why.isEmpty() ? QStringLiteral("Wait for the emulator to stop.") : why);
        return;
    }

    m_busy = true;
    m_inventory->setEnabled(false);
    m_rescan->setEnabled(false);
    m_import->setEnabled(false);
    m_progress->setState(ProgressBlock::State::Running);
    m_progress->setSubtitle(QStringLiteral("Preparing local save files"));
    m_progress->setFraction(-1);
    const QString marker = m_s.gate.busyMarker();
    const QPointer<SavesPage> self = this;
    QThreadPool::globalInstance()->start([self, marker, success, job = std::move(job)] {
        const QString blocked = ProcessGate::externalFor(marker, true).reason();
        const QString error = !blocked.isEmpty() ? blocked : job([self](qint64 done, qint64 total) {
            QMetaObject::invokeMethod(qApp, [self, done, total] {
                if (self)
                    self->showProgress(done, total);
            });
        });
        QMetaObject::invokeMethod(qApp, [self, success, error] {
            if (!self)
                return;
            self->m_busy = false;
            self->m_s.gate.release(ProcessGate::Owner::Saves);
            self->m_inventory->setEnabled(true);
            self->m_import->setEnabled(self->m_title.has_value());
            self->m_progress->setState(error.isEmpty() ? ProgressBlock::State::Finished : ProgressBlock::State::Failed);
            self->m_progress->setSubtitle(error.isEmpty() ? success : error);
            self->m_progress->setFraction(error.isEmpty() ? 1 : -1);
            self->refresh();
        });
    });
}

void SavesPage::showProgress(qint64 done, qint64 total)
{
    if (total <= 0)
        return;
    m_progress->setFraction(double(done) / double(total));
    m_progress->setSubtitle(QStringLiteral("%1 of %2").arg(Format::bytes(done), Format::bytes(total)));
}

void SavesPage::showArchiveProgressForScreenshot()
{
    m_progress->setTitle(QStringLiteral("Creating share ZIP"));
    m_progress->setState(ProgressBlock::State::Running);
    showProgress(384 * 1024, 640 * 1024);
    m_progress->show();
}
