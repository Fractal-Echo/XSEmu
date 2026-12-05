#include "RunnerManager.h"

#include "AppSettings.h"
#include "CustomRunner.h"
#include "Paths.h"
#include "RunnerInstall.h"
#include "RunnerUpdate.h"

#include <QCoreApplication>
#include <QDir>
#include <QDirIterator>
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonObject>
#include <QSaveFile>
#include <QThreadPool>

#include <utility>

namespace {

QJsonObject readJson(const QString& path)
{
    QFile f(path);
    if (!f.open(QIODevice::ReadOnly))
        return {};
    return QJsonDocument::fromJson(f.readAll()).object();
}

QJsonObject installRecord(const QString& id) { return readJson(QDir(Paths::runnerDir(id)).filePath(QStringLiteral("runner.json"))); }

QString clean(const QString& path) { return path.isEmpty() ? QString() : QDir::cleanPath(QDir::fromNativeSeparators(path)); }

// Paths from clean(): Windows file names (and drive letters) ignore case, so C:/Runners is c:/runners there.
#ifdef Q_OS_WIN
constexpr Qt::CaseSensitivity kPathCase = Qt::CaseInsensitive;
#else
constexpr Qt::CaseSensitivity kPathCase = Qt::CaseSensitive;
#endif
bool samePath(const QString& a, const QString& b) { return a.compare(b, kPathCase) == 0; }
bool inside(const QString& path, const QString& dir) { return samePath(path, dir) || path.startsWith(dir + QLatin1Char('/'), kPathCase); }

struct Tree {
    qint64 files = 0;
    qint64 bytes = 0;
};

Tree measure(const QString& dir)
{
    Tree t;
    QDirIterator it(dir, QDir::Files | QDir::Hidden | QDir::System | QDir::NoSymLinks, QDirIterator::Subdirectories);
    while (it.hasNext()) {
        it.next();
        ++t.files;
        t.bytes += it.fileInfo().size();
    }
    return t;
}

}

RunnerManager::RunnerManager(QObject* parent)
    : QObject(parent)
    , m_updates(new RunnerUpdate(this))
    , m_catalog(new RunnerCatalogFetch(this))
{
    connect(m_updates, &RunnerUpdate::changed, this, &RunnerManager::updatesChanged);
    connect(m_catalog, &RunnerCatalogFetch::started, this, &RunnerManager::catalogStatusChanged);
    connect(m_catalog, &RunnerCatalogFetch::finished, this, [this](bool, const QStringList& ids) {
        // every page that shows a runner follows one of these three: the cards, Runs with, Game details,
        // Warm-up, the sidebar's update count
        for (const QString& id : ids) {
            emit catalogChanged(id);
            emit changed(id);
            emit stateChanged(id);
        }
        emit catalogStatusChanged();
        if (std::exchange(m_checkAfterCatalog, false))
            checkForUpdates();
    });
}

RunnerManager::~RunnerManager()
{
    if (m_task) {
        // no finished() into a half-destroyed manager (`m_settings` is a QPointer: it is null if the
        // settings were destroyed first, whichever order `Services` destroys its members in)
        m_task->disconnect(this);
        m_task->cancel();
        // a move-and-rebuild writes the new folder before it builds: stopping here must put the runner
        // back where its working copy is, or a restart looks for it in a folder that never got one
        if (m_rebuild && m_settings) {
            m_settings->disconnect(this);
            m_settings->setRunnerLocation(m_rebuild->id, m_rebuild->previous);
        }
    }
}

void RunnerManager::setSettings(AppSettings* settings)
{
    m_settings = settings;
    // the custom entries' installs are read where this settings say runners live, before
    // applyLocations() hands the same folders to Paths
    Paths::setRunnersFolder(settings->runnersFolder());
    Paths::setRunnerLocations(settings->runnerLocations());
    const QVariantMap custom = settings->customRunners();
    for (auto it = custom.cbegin(); it != custom.cend(); ++it) {
        const QVariantMap source = it.value().toMap();
        std::optional<RunnerSpec> runner;
        if (it.key().startsWith(QLatin1String("local:")))
            runner = CustomRunner::victoryLocal(source.value(QStringLiteral("name")).toString(),
                                                source.value(QStringLiteral("localDir")).toString(),
                                                QJsonObject::fromVariantMap(source));
        else
            runner = CustomRunner::victory(it.key(), QJsonObject::fromVariantMap(source));
        if (!runner)
            continue;
        // The install record holds the contract the program on disk was built with; prefer it over
        // import-time values so a restart never reattaches stale flags. A present "play" field marks
        // a complete installed contract (its "precache" may be absent, meaning the source defines none).
        // Remote imports made before contracts were recorded can still recover theirs from the pinned
        // checkout, which keeps the launch and warm-up commands in step with the installed executable.
        QJsonObject merged = QJsonObject::fromVariantMap(source);
        bool hasContract = false;
        const QJsonObject rec = installRecord(runner->id);
        if (rec.contains(QStringLiteral("play"))) {
            merged.insert(QStringLiteral("play"), rec.value(QStringLiteral("play")));
            if (rec.contains(QStringLiteral("precache")))
                merged.insert(QStringLiteral("precache"), rec.value(QStringLiteral("precache")));
            else
                merged.remove(QStringLiteral("precache"));
            hasContract = true;
        } else if (!runner->isLocal()) {
            if (const auto contract = CustomRunner::readLocalContract(runner->checkoutDir())) {
                merged.insert(QStringLiteral("play"), contract->play);
                if (!contract->precache.isEmpty())
                    merged.insert(QStringLiteral("precache"), contract->precache);
                else
                    merged.remove(QStringLiteral("precache"));
                hasContract = true;
            }
        }
        if (hasContract) {
            if (runner->isLocal()) {
                if (const auto refreshed = CustomRunner::victoryLocal(source.value(QStringLiteral("name")).toString(),
                                                                       source.value(QStringLiteral("localDir")).toString(), merged))
                    runner = refreshed;
            } else {
                if (const auto refreshed = CustomRunner::victory(it.key(), merged))
                    runner = refreshed;
            }
        }
        m_custom.insert_or_assign(runner->id, *runner);
        if (source.value(QStringLiteral("installed")).toBool())
            m_installedCustom.insert(runner->id);
        else if (!installRecord(runner->id).isEmpty()) {
            // installed by a launcher that did not record it yet: its folder going later means "Not
            // found", not "never installed"
            m_installedCustom.insert(runner->id);
            settings->markCustomRunnerInstalled(it.key());
        }
    }
    applyLocations();
    connect(settings, &AppSettings::changed, this, [this](const QString& key) {
        if (key == QLatin1String(AppSettings::Key::RunnersFolder) || key == QLatin1String(AppSettings::Key::RunnerLocations))
            applyLocations();
    });
}

void RunnerManager::setInUseCheck(std::function<QString(const QString& id)> check) { m_inUse = std::move(check); }

const RunnerSpec* RunnerManager::spec(const QString& id) const
{
    const auto found = m_custom.find(id);
    return found == m_custom.end() ? Runners::find(id) : &found->second;
}

QList<const RunnerSpec*> RunnerManager::specs() const
{
    QList<const RunnerSpec*> out;
    for (const RunnerSpec& runner : Runners::curated())
        out << &runner;
    for (const auto& entry : m_custom)
        out << &entry.second;
    return out;
}

RunnerManager::StagedCustom RunnerManager::stageCustomReplacement(const QString& id, const QString& key)
{
    StagedCustom staged;
    staged.id = id;
    staged.key = key;
    if (const auto it = m_custom.find(id); it != m_custom.end())
        staged.previousSpec = it->second;
    if (m_settings) {
        const QVariantMap all = m_settings->customRunners();
        for (auto it = all.begin(); it != all.end(); ++it) {
            if (it.key().compare(key, Qt::CaseInsensitive) != 0)
                continue;
            staged.key = it.key();
            staged.previousSettings = it.value().toMap();
            staged.hadSettings = true;
            break;
        }
    }
    return staged;
}

void RunnerManager::restoreCustomReplacement(const StagedCustom& staged)
{
    if (staged.previousSpec)
        m_custom.insert_or_assign(staged.id, *staged.previousSpec);
    else {
        m_custom.erase(staged.id);
        m_installedCustom.remove(staged.id);
    }
    if (m_settings) {
        if (staged.hadSettings)
            m_settings->setCustomRunner(staged.key, staged.previousSettings);
        else
            m_settings->unsetCustomRunner(staged.key);
    }
    emit catalogChanged(staged.id);
}

void RunnerManager::watchCustomReplacement(const StagedCustom& staged)
{
    disconnect(m_customWatch);
    m_customWatch = connect(this, &RunnerManager::installFinished, this,
                            [this, staged](const QString& doneId, bool ok, const QString&) {
                                if (doneId != staged.id)
                                    return;
                                disconnect(m_customWatch);
                                if (!ok)
                                    restoreCustomReplacement(staged);
                            });
}

std::optional<RunnerManager::StagedCustom> RunnerManager::refreshLocalContract(const QString& id)
{
    const RunnerSpec* spec = this->spec(id);
    if (!spec || !spec->isLocal() || !m_settings)
        return std::nullopt;
    const QVariantMap all = m_settings->customRunners();
    QVariantMap entry;
    QString storedKey = spec->settingsKey();
    for (auto it = all.begin(); it != all.end(); ++it) {
        if (it.key().compare(storedKey, Qt::CaseInsensitive) != 0)
            continue;
        storedKey = it.key();
        entry = it.value().toMap();
        break;
    }
    if (entry.isEmpty())
        return std::nullopt;
    const QJsonObject resolved =
        CustomRunner::resolveLocalSource(spec->localSource, QJsonObject::fromVariantMap(entry));
    const auto refreshed = CustomRunner::victoryLocal(entry.value(QStringLiteral("name")).toString(),
                                                      spec->localSource, resolved);
    if (!refreshed)
        return std::nullopt; // unreadable now: the install's own source check reports it
    // Skip only when both agree with the folder: the entry may match while the active spec
    // still carries an older contract, and the build would then use the stale one. The tables
    // check is part of the comparison, so a user-placed tables file is never refetched away.
    const bool entryMatches = resolved.value(QStringLiteral("play")).toVariant() == entry.value(QStringLiteral("play"))
        && resolved.value(QStringLiteral("precache")).toVariant() == entry.value(QStringLiteral("precache"))
        && resolved.value(QStringLiteral("needsTables")).toVariant() == entry.value(QStringLiteral("needsTables"));
    const bool specMatches = refreshed->launchArgs == spec->launchArgs
        && refreshed->precacheMethod == spec->precacheMethod
        && refreshed->buildSteps == spec->buildSteps
        && refreshed->artifacts == spec->artifacts
        && refreshed->executable == spec->executable
        && refreshed->runtimeFetchArgs == spec->runtimeFetchArgs
        && refreshed->runtimeFetchFromNuget == spec->runtimeFetchFromNuget;
    if (entryMatches && specMatches)
        return std::nullopt;
    const StagedCustom staged = stageCustomReplacement(id, storedKey);
    entry.insert(QStringLiteral("play"), resolved.value(QStringLiteral("play")).toVariant());
    if (resolved.contains(QStringLiteral("precache")))
        entry.insert(QStringLiteral("precache"), resolved.value(QStringLiteral("precache")).toVariant());
    else
        entry.remove(QStringLiteral("precache"));
    entry.insert(QStringLiteral("needsTables"), resolved.value(QStringLiteral("needsTables")).toVariant());
    m_custom.insert_or_assign(id, *refreshed);
    m_settings->setCustomRunner(storedKey, entry);
    emit catalogChanged(id);
    return staged;
}

QString RunnerManager::defaultRunner(const AppSettings& settings) const
{
    const QString stored = settings.defaultRunner();
    if (spec(stored))
        return stored;
    const QList<const RunnerSpec*> all = specs();
    for (const bool replaced : {false, true}) {
        for (const RunnerSpec* r : all) {
            if (r->replacedBy.isEmpty() != replaced && isRunnable(r->id))
                return r->id;
        }
    }
    return {};
}

QString RunnerManager::runnerFor(const AppSettings& settings, const QString& titleId) const
{
    const QString chosen = settings.runnerFor(titleId);
    return spec(chosen) ? chosen : defaultRunner(settings);
}

bool RunnerManager::buildCustom(const QString& repo, const QJsonObject& source, QString* error)
{
    const auto runner = CustomRunner::victory(repo, source);
    if (!m_settings || !runner || !runner->isPinned()) {
        *error = QStringLiteral("A compatible GitHub repository and Windows are required.");
        return false;
    }
    if (m_task || m_move || m_removing.contains(runner->id) || (m_inUse && !m_inUse(runner->id).isEmpty())) {
        *error = QStringLiteral("Stop the active runner operation before starting this build.");
        return false;
    }
    const QString id = runner->id;
    const StagedCustom staged = stageCustomReplacement(id, runner->settingsKey());
    m_custom.insert_or_assign(id, *runner);
    m_settings->setCustomRunner(runner->settingsKey(), source.toVariantMap());
    emit catalogChanged(id);
    watchCustomReplacement(staged);
    if (!install(id, error)) {
        disconnect(m_customWatch);
        restoreCustomReplacement(staged);
        return false;
    }
    return true;
}

bool RunnerManager::setCustomSummary(const QString& id, const QString& summary, QString* error)
{
    auto refuse = [this, id, error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    const auto found = m_custom.find(id);
    if (found == m_custom.end() || !found->second.isLocal())
        return refuse(QStringLiteral("Only a runner added from a local folder has an editable description."));
    if (!m_settings)
        return refuse(QStringLiteral("Changing the description needs the launcher settings."));
    if (const QString busy = busyReason(id); !busy.isEmpty())
        return refuse(busy);
    const QString text = summary.trimmed().left(CustomRunner::kLocalSummaryMaxLength);
    found->second.summary = text.isEmpty() ? CustomRunner::defaultLocalSummary() : text;
    // An empty description removes the stored one, so the stock line comes back.
    if (!m_settings->setCustomRunnerValue(found->second.settingsKey(), QStringLiteral("summary"), text))
        return refuse(QStringLiteral("That runner is not in the launcher settings any more."));
    emit catalogChanged(id);
    return true;
}

bool RunnerManager::buildCustomLocal(const QString& name, const QString& dir, const QJsonObject& source, QString* error)
{
    // The folder as it is now decides the contract, not the import-time values: it may have
    // changed between the dialog's check and this build.
    const QJsonObject resolved = CustomRunner::resolveLocalSource(dir, source);
    const auto runner = CustomRunner::victoryLocal(name, dir, resolved);
    if (!m_settings || !runner || !runner->isPinned()) {
        *error = QStringLiteral("A compatible local runner folder and Windows are required.");
        return false;
    }
    if (m_task || m_move || m_removing.contains(runner->id) || (m_inUse && !m_inUse(runner->id).isEmpty())) {
        *error = QStringLiteral("Stop the active runner operation before starting this build.");
        return false;
    }
    const QString id = runner->id;
    const QString key = runner->settingsKey();
    const StagedCustom staged = stageCustomReplacement(id, key);
    m_custom.insert_or_assign(id, *runner);
    QVariantMap stored = resolved.toVariantMap();
    stored.insert(QStringLiteral("localDir"), dir);
    stored.insert(QStringLiteral("name"), name);
    m_settings->setCustomRunner(key, stored);
    emit catalogChanged(id);
    watchCustomReplacement(staged);
    if (!install(id, error)) {
        disconnect(m_customWatch);
        restoreCustomReplacement(staged);
        return false;
    }
    return true;
}

void RunnerManager::applyLocations()
{
    Paths::setRunnersFolder(m_settings->runnersFolder());
    Paths::setRunnerLocations(m_settings->runnerLocations());
    m_sizes.clear();
    for (const RunnerSpec* r : specs()) {
        if (r->shipsWithLauncher())
            continue;
        emit changed(r->id);
        emit stateChanged(r->id);
    }
}

void RunnerManager::setLocation(const QString& id, const QString& folder)
{
    m_settings->setRunnerLocation(id, samePath(clean(folder), clean(Paths::runnersDir())) ? QString() : clean(folder));
}

QString RunnerManager::location(const QString& id) const { return Paths::runnerLocation(id); }

QString RunnerManager::busyReason(const QString& id) const
{
    const RunnerSpec* spec = this->spec(id);
    const QString name = spec ? spec->name : id;
    if (m_removing.contains(id))
        return QStringLiteral("%1 is being uninstalled; wait for it to finish.").arg(name);
    if (m_move) {
        const RunnerSpec* moving = this->spec(m_move->id);
        return QStringLiteral("%1 is being moved; wait for it to finish.").arg(moving ? moving->name : m_move->id);
    }
    if (m_task && m_taskId == id) {
        const bool building = spec && spec->install == RunnerSpec::Install::BuildFromSource;
        return QStringLiteral("%1 is %2; wait for it or cancel it first.").arg(name, building ? QStringLiteral("building") : QStringLiteral("installing"));
    }
    return m_inUse ? m_inUse(id) : QString();
}

bool RunnerManager::relocate(const QString& id, const QString& folder, Relocation how, QString* error)
{
    auto refuse = [error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return refuse(QStringLiteral("That runner is not in the list any more."));
    if (spec->shipsWithLauncher())
        return refuse(QStringLiteral("%1 comes with the launcher; it has no folder of its own to move.").arg(spec->name));
    if (!m_settings)
        return refuse(QStringLiteral("Runner locations need the launcher settings."));
    if (const QString busy = busyReason(id); !busy.isEmpty())
        return refuse(busy);
    const QString target = clean(folder);
    if (target.isEmpty() || !QDir::isAbsolutePath(target))
        return refuse(QStringLiteral("Pick a folder for %1.").arg(spec->name));
    const QString from = clean(Paths::runnerDir(id));
    const QString to = clean(QDir(target).filePath(id));
    if (samePath(to, from))
        return refuse(QStringLiteral("%1 is already in %2.").arg(spec->name, QDir::toNativeSeparators(target)));
    if (inside(to, from))
        return refuse(QStringLiteral("%1 can't move into its own folder.").arg(spec->name));
    if (QDir(to).exists() && !QDir(to).isEmpty(QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden | QDir::System))
        return refuse(QStringLiteral("%1 already has a %2 folder; pick another folder or delete that one first.").arg(QDir::toNativeSeparators(target), id));

    const QJsonObject rec = installRecord(id);
    if (how == Relocation::Rebuild && !rec.isEmpty()) {
        const QString installed = rec.value(QLatin1String("version")).toString();
        RunnerSpec same;
        if (!installed.isEmpty() && !specForVersion(*spec, installed, &same)) {
            // a custom runner is never checked for updates, so that advice would lead nowhere
            return refuse(spec->custom
                              ? QStringLiteral("%1 is installed at %2, which is not the commit you imported. Move it instead of rebuilding; a rebuild installs %3.")
                                    .arg(spec->name, installed, spec->pinnedVersion().left(7))
                              : QStringLiteral("%1 is installed at %2, which this launcher can no longer install. Check for updates, or move it instead of rebuilding.").arg(spec->name, installed));
        }
        // the program folder before the switch, where the Direct3D 12 runtime a user placed beside the
        // program lives; it has to be read now, while the spec still resolves to the old location
        m_rebuild = Rebuild{id, m_settings->runnerLocations().value(id), from, spec->installDir(), installed};
        setLocation(id, target);
        if (!installVersion(id, installed, error)) {
            m_settings->setRunnerLocation(id, m_rebuild->previous);
            m_rebuild.reset();
            return false;
        }
        return true;
    }
    if (!QFileInfo::exists(from)) {
        setLocation(id, target);
        emit relocated(id, true, {});
        return true;
    }

    const QString exeRel = rec.isEmpty() ? QString() : QDir(from).relativeFilePath(QDir(spec->installDir()).filePath(rec.value(QLatin1String("executable")).toString()));
    m_move = Move{id, target, to, 0, -1, QDateTime::currentDateTime()};
    emit changed(id);
    emit stateChanged(id);
    const QPointer<RunnerManager> self = this;
    QThreadPool::globalInstance()->start([self, id, from, to, exeRel] {
        const auto progress = [self, id](qint64 done, qint64 total) {
            QMetaObject::invokeMethod(qApp, [self, id, done, total] {
                if (!self || !self->m_move || self->m_move->id != id)
                    return;
                self->m_move->done = done;
                self->m_move->total = total;
                emit self->changed(id);
            });
        };
        QString why;
        QString note;
        const bool ok = moveFolder(from, to, exeRel, &why, &note, progress);
        QMetaObject::invokeMethod(qApp, [self, ok, why, note] {
            if (self)
                self->finishMove(ok, ok ? note : why);
        });
    });
    return true;
}

void RunnerManager::finishMove(bool ok, const QString& message)
{
    const Move move = *m_move;
    m_move.reset();
    if (ok)
        setLocation(move.id, move.folder);
    m_sizes.remove(move.id);
    emit changed(move.id);
    emit stateChanged(move.id);
    emit relocated(move.id, ok, message);
}

bool RunnerManager::moveFolder(const QString& from, const QString& to, const QString& exeRel, QString* error, QString* note,
                               const std::function<void(qint64, qint64)>& progress, bool allowRename)
{
    auto failed = [error, to](const QString& why) {
        QDir(to).removeRecursively();
        *error = why;
        return false;
    };
    QDir().mkpath(QFileInfo(to).absolutePath());
    if (allowRename && QDir(to).exists() && QDir(to).isEmpty(QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden | QDir::System))
        QDir().rmdir(to);
    if (allowRename && QDir().rename(from, to)) {
        if (!exeRel.isEmpty() && !QFileInfo::exists(QDir(to).filePath(exeRel))) {
            QDir().rename(to, from);
            *error = QStringLiteral("After the move %1 was missing, so the runner stayed where it was.").arg(QDir::toNativeSeparators(exeRel));
            return false;
        }
        return true;
    }

    if (!QFileInfo(from).isDir()) {
        *error = QStringLiteral("%1 is not there any more.").arg(QDir::toNativeSeparators(from));
        return false;
    }
    // another drive: copy every file, check the copy, then delete the original
    const Tree source = measure(from);
    qint64 done = 0;
    qint64 reported = 0;
    if (progress)
        progress(0, source.bytes);
    QDirIterator it(from, QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden | QDir::System | QDir::NoSymLinks, QDirIterator::Subdirectories);
    if (!QDir().mkpath(to))
        return failed(QStringLiteral("Cannot create %1.").arg(QDir::toNativeSeparators(to)));
    while (it.hasNext()) {
        it.next();
        const QFileInfo fi = it.fileInfo();
        const QString dst = QDir(to).filePath(QDir(from).relativeFilePath(fi.absoluteFilePath()));
        if (fi.isDir()) {
            if (!QDir().mkpath(dst))
                return failed(QStringLiteral("Cannot create %1.").arg(QDir::toNativeSeparators(dst)));
            continue;
        }
        QDir().mkpath(QFileInfo(dst).absolutePath());
        QFile src(fi.absoluteFilePath());
        if (!src.copy(dst))
            return failed(QStringLiteral("Cannot copy %1: %2. Nothing was moved.").arg(QDir::toNativeSeparators(fi.absoluteFilePath()), src.errorString()));
        done += fi.size();
        if (progress && (done - reported > 64LL * 1024 * 1024 || done == source.bytes)) {
            reported = done;
            progress(done, source.bytes);
        }
    }
    const Tree copy = measure(to);
    if (copy.files != source.files || copy.bytes != source.bytes)
        return failed(QStringLiteral("The copy has %1 files and %2 bytes, the original %3 and %4, so nothing was moved.")
                          .arg(copy.files).arg(copy.bytes).arg(source.files).arg(source.bytes));
    if (!exeRel.isEmpty() && (!QFileInfo::exists(QDir(to).filePath(exeRel)) || QFileInfo(QDir(to).filePath(exeRel)).size() != QFileInfo(QDir(from).filePath(exeRel)).size()))
        return failed(QStringLiteral("The copied %1 does not match the original, so nothing was moved.").arg(QDir::toNativeSeparators(exeRel)));
    if (!QDir(from).removeRecursively() && note)
        *note = QStringLiteral("Moved. Some files in %1 could not be deleted; delete that folder yourself.").arg(QDir::toNativeSeparators(from));
    return true;
}

bool RunnerManager::setRunnersFolder(const QString& folder, QString* error)
{
    auto refuse = [error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    if (!m_settings)
        return refuse(QStringLiteral("The Runners folder needs the launcher settings."));
    if (Paths::runnersDirFromEnvironment())
        return refuse(QStringLiteral("XSEMU_RUNNERS_DIR sets the Runners folder; unset it to choose one here."));
    if (m_task) {
        const RunnerSpec* busy = this->spec(m_taskId);
        return refuse(QStringLiteral("%1 is installing and uses the Runners folder; wait for it or cancel it first.").arg(busy ? busy->name : m_taskId));
    }
    if (m_move)
        return refuse(busyReason(m_move->id));
    const QString next = clean(folder).isEmpty() ? Paths::defaultRunnersDir() : clean(folder);
    const QString current = Paths::runnersDir();
    if (next != current) {
        const QHash<QString, QString> locations = m_settings->runnerLocations();
        for (const RunnerSpec* r : specs()) {
            if (!r->shipsWithLauncher() && !locations.contains(r->id) && QFileInfo::exists(Paths::runnerDir(r->id)))
                m_settings->setRunnerLocation(r->id, current);
        }
    }
    m_settings->setRunnersFolder(next == Paths::defaultRunnersDir() ? QString() : next);
    return true;
}

RunnerManager::Status RunnerManager::status(const QString& id) const
{
    if (m_simulated.contains(id))
        return m_simulated.value(id);
    Status s;
    const RunnerSpec* spec = this->spec(id);
    if (!spec) {
        s.state = State::Unavailable;
        return s;
    }
    s.pinnedVersion = spec->pinnedVersion();
    if (spec->shipsWithLauncher()) {
        // nothing to install: the protocol Core is found through the emulator path
        s.state = State::BuiltIn;
        return s;
    }
    const QJsonObject rec = installRecord(id);
    if (!rec.isEmpty()) {
        s.installedVersion = rec.value(QLatin1String("version")).toString();
        s.installedFrom = RunnerSpec::forPeople(rec.value(QLatin1String("source")).toString());
        s.executable = QDir(spec->installDir()).filePath(rec.value(QLatin1String("executable")).toString());
        if (QFileInfo(spec->installDir() + QStringLiteral(".old")).isDir())
            s.previousVersion = rec.value(QLatin1String("previousVersion")).toString();
    }
    if (m_taskId == id && m_task) {
        s.state = State::Installing;
        s.progress = m_task->progress();
        return s;
    }
    if (m_removing.contains(id)) {
        s.state = State::Uninstalling;
        s.progress.detail = QDir::toNativeSeparators(Paths::runnerDir(id));
        return s;
    }
    if (m_move && m_move->id == id) {
        s.state = State::Moving;
        s.progress.step = QStringLiteral("Moving");
        s.progress.bytes = true;
        s.progress.done = m_move->done;
        s.progress.total = m_move->total;
        s.progress.detail = QDir::toNativeSeparators(m_move->to);
        s.progress.startedAt = m_move->startedAt;
        return s;
    }
    s.error = m_errors.value(id);
    if (s.error.isEmpty())
        s.error = RunnerSpec::forPeople(readJson(RunnerInstall::failurePath(id)).value(QLatin1String("error")).toString());
    s.updateCheckedAt = m_updates->checkedAt();
    s.updateCheckFailed = m_updates->failed();
    if (!rec.isEmpty()) {
        // also for a copy whose program is missing: the dialog that repairs it shows what install()
        // will take, and installConfirmed() can then compare against exactly that
        const Target want = target(*spec, s.installedVersion);
        s.updateVersion = want.version;
        s.updateFromUpstream = want.upstream;
        s.updateVerified = want.verified;
        s.mustUpdate = spec->isBrokenVersion(s.installedVersion);
        const RunnerUpdate::Entry entry = m_updates->entry(spec->id);
        if (want.version.isEmpty() && !s.installedVersion.isEmpty()
            && s.installedVersion.compare(spec->pinnedVersion(), Qt::CaseInsensitive) != 0 && isKnownVersion(*spec, s.installedVersion)) {
            s.repairVersion = s.installedVersion;
            s.repairVerified = entry.version().compare(s.installedVersion, Qt::CaseInsensitive) == 0 ? entry.verified() : true;
        }
    }
    if (!rec.isEmpty() && !QFileInfo::exists(s.executable)) {
        s.state = State::Failed;
        s.error = !spec->replacedBy.isEmpty()
            ? QStringLiteral("Some files of %1 were left in %2. %1 can no longer be installed; uninstall to delete them.")
                  .arg(spec->name, QDir::toNativeSeparators(Paths::runnerDir(id)))
            : m_errors.value(id, QStringLiteral("Some files of %1 were left in %2. Install it again over them, or uninstall to delete them.")
                                     .arg(spec->name, QDir::toNativeSeparators(Paths::runnerDir(id))));
    } else if (!rec.isEmpty()) {
        s.state = s.updateVersion.isEmpty() ? State::Installed : State::UpdateAvailable;
    } else if (!spec->replacedBy.isEmpty()) {
        s.state = State::Unavailable; // an install of it that failed before is not offered again
        s.error.clear();
    } else if (!s.error.isEmpty())
        s.state = State::Failed;
    else if (spec->custom && m_installedCustom.contains(id))
        s.state = State::Missing; // it was installed once and its folder is not there any more
    else
        s.state = spec->isPinned() ? State::NotInstalled : State::Unavailable;
    return s;
}

RunnerManager::Target RunnerManager::target(const RunnerSpec& spec, const QString& installed) const
{
    Target want;
    if (spec.shipsWithLauncher() || !spec.isPinned() || !spec.replacedBy.isEmpty())
        return want; // nothing on this PC to install: no update can be offered either
    const QString pin = spec.pinnedVersion();
    if (installed.isEmpty() || spec.isBrokenVersion(installed)) {
        // a record without a version (an old or hand-edited install), or a version the catalog lists as
        // broken: the pin is what to install
        want.version = pin;
        return want;
    }
    if (spec.custom) {
        // a runner the user added only ever installs the commit it was imported at: a copy that says
        // anything else is offered that commit, never an upstream one
        if (installed.compare(pin, Qt::CaseInsensitive) != 0)
            want.version = pin;
        return want;
    }
    const RunnerUpdate::Entry entry = m_updates->entry(spec.id);
    // a source archive is versioned like a release: a newer pin is offered, nothing else
    if (spec.install == RunnerSpec::Install::BuildFromSource && !spec.buildsFromArchive()) {
        if (entry.kind == RunnerUpdate::Kind::Commit && !entry.commit.isEmpty()) {
            if (spec.isBrokenVersion(entry.commit.left(7)))
                return want; // upstream's newest commit is broken: the installed one stays
            const bool current = entry.commit.startsWith(installed, Qt::CaseInsensitive) || installed.startsWith(entry.commit, Qt::CaseInsensitive);
            if (current)
                return want; // the installed commit is what upstream has, even if the pin is an older one
            want.upstream = true;
            want.version = entry.version();
            return want;
        }
        const bool current = !pin.isEmpty() && (pin.startsWith(installed, Qt::CaseInsensitive) || installed.startsWith(pin, Qt::CaseInsensitive));
        if (!current)
            want.version = pin;
        return want;
    }
    const QString upstream = entry.version();
    const bool upstreamNewer = !upstream.isEmpty() && !spec.isBrokenVersion(upstream) && RunnerUpdate::isNewerTag(upstream, installed);
    const bool pinNewer = RunnerUpdate::isNewerTag(pin, installed);
    if (upstreamNewer && (!pinNewer || RunnerUpdate::isNewerTag(upstream, pin))) {
        want.upstream = true;
        want.version = upstream;
        want.verified = entry.verified();
    } else if (pinNewer) {
        want.version = pin;
    }
    return want;
}

RunnerSpec RunnerManager::updateSpec(const RunnerSpec& spec) const { return specForEntry(spec, m_updates->entry(spec.id)); }

namespace {

// Swaps two directories through a third name: a -> via, b -> a, via -> b. A step that fails puts
// back what the step before it moved, so either both swapped or neither moved.
bool swapDirectories(const QString& a, const QString& b, const QString& via)
{
    QDir(via).removeRecursively();
    if (!QDir().rename(a, via))
        return false;
    if (!QDir().rename(b, a)) {
        QDir().rename(via, a);
        return false;
    }
    if (!QDir().rename(via, b)) {
        QDir().rename(a, b);
        QDir().rename(via, a);
        return false;
    }
    return true;
}

} // namespace

bool RunnerManager::rollback(const QString& id, QString* error)
{
    auto refuse = [error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return refuse(QStringLiteral("That runner is not in the list any more."));
    if (spec->shipsWithLauncher())
        return refuse(QStringLiteral("%1 comes with the launcher and cannot be rolled back here.").arg(spec->name));
    if (const QString busy = busyReason(id); !busy.isEmpty())
        return refuse(busy);
    const QJsonObject rec = installRecord(id);
    const QString app = spec->installDir();
    const QString old = app + QStringLiteral(".old");
    const QString previous = rec.value(QLatin1String("previousVersion")).toString();
    const QString previousExe = rec.value(QLatin1String("previousExecutable")).toString(spec->executable);
    if (previous.isEmpty() || !QFileInfo(old).isDir())
        return refuse(QStringLiteral("%1 has no copy from before its last install to go back to.").arg(spec->name));
    if (!QFileInfo::exists(QDir(old).filePath(previousExe)))
        return refuse(QStringLiteral("The kept copy of %1 is incomplete; install the version you want instead.").arg(spec->name));
    // The record keeps the installed copy's CLI contract and the kept copy's, so a rollback
    // swaps them with the folders: without it the restored program would run with the wrong flags.
    // Either side may be absent (legacy metadata): an absent side is never filled in from the
    // other, so an explicit "no precache command" ("precache" present but empty) stays distinct
    // from an unknown contract.
    const bool hasContract = rec.contains(QStringLiteral("play")) || rec.contains(QStringLiteral("precache"))
        || rec.contains(QStringLiteral("previousPlay")) || rec.contains(QStringLiteral("previousPrecache"));
    // The spec the restored copy runs with: rebuilt before anything moves, so a failure here
    // refuses while both copies are still where they were.
    std::optional<RunnerSpec> restoredSpec;
    QString storedKey;
    QVariantMap restoredEntry;
    if (spec->custom && m_settings && hasContract) {
        const QVariantMap all = m_settings->customRunners();
        for (auto it = all.begin(); it != all.end(); ++it) {
            if (it.key().compare(spec->settingsKey(), Qt::CaseInsensitive) != 0)
                continue;
            storedKey = it.key();
            restoredEntry = it.value().toMap();
            break;
        }
        if (!storedKey.isEmpty()) {
            // The kept copy's contract where known; keys it lacks are removed rather than
            // substituted, so the rebuilt spec never runs commands the restored copy may
            // not have.
            QJsonObject updated = QJsonObject::fromVariantMap(restoredEntry);
            if (rec.contains(QStringLiteral("previousPlay")))
                updated.insert(QStringLiteral("play"), rec.value(QStringLiteral("previousPlay")));
            else
                updated.remove(QStringLiteral("play"));
            if (rec.contains(QStringLiteral("previousPrecache")))
                updated.insert(QStringLiteral("precache"), rec.value(QStringLiteral("previousPrecache")));
            else
                updated.remove(QStringLiteral("precache"));
            if (spec->isLocal())
                restoredSpec = CustomRunner::victoryLocal(restoredEntry.value(QStringLiteral("name")).toString(),
                                                          spec->localSource, updated);
            else
                restoredSpec = CustomRunner::victory(spec->repo, updated);
            if (!restoredSpec)
                return refuse(QStringLiteral("Could not read the kept copy's command line for %1.").arg(spec->name));
            restoredEntry = updated.toVariantMap();
        }
    }
    // the two copies swap places, so a second rollback undoes the first
    const QString parking = app + QStringLiteral(".rollback");
    QDir(parking).removeRecursively();
    if (!QDir().rename(app, parking)) {
        return refuse(QStringLiteral("The installed %1 is in use; stop it and try again.").arg(spec->name));
    }
    if (!QDir().rename(old, app)) {
        QDir().rename(parking, app);
        return refuse(QStringLiteral("Could not put the kept copy of %1 back.").arg(spec->name));
    }
    if (!QDir().rename(parking, old)) {
        QDir().rename(app, old);
        QDir().rename(parking, app);
        return refuse(QStringLiteral("Could not keep the copy of %1 being replaced.").arg(spec->name));
    }
    QJsonObject next{{QStringLiteral("id"), id},
                     {QStringLiteral("version"), previous},
                     {QStringLiteral("executable"), previousExe},
                     {QStringLiteral("installedAt"), QDateTime::currentDateTimeUtc().toString(Qt::ISODate)},
                     {QStringLiteral("previousVersion"), rec.value(QLatin1String("version"))},
                     {QStringLiteral("previousExecutable"), rec.value(QLatin1String("executable"))}};
    // Stash the installed copy's contract as the new previous one, and restore the kept
    // copy's where it is known. Sides with no metadata stay absent: nothing is substituted.
    if (rec.contains(QStringLiteral("play")))
        next.insert(QStringLiteral("previousPlay"), rec.value(QStringLiteral("play")));
    if (rec.contains(QStringLiteral("previousPlay")))
        next.insert(QStringLiteral("play"), rec.value(QStringLiteral("previousPlay")));
    if (rec.contains(QStringLiteral("precache")))
        next.insert(QStringLiteral("previousPrecache"), rec.value(QStringLiteral("precache")));
    if (rec.contains(QStringLiteral("previousPrecache")))
        next.insert(QStringLiteral("precache"), rec.value(QStringLiteral("previousPrecache")));
    QSaveFile record(QDir(Paths::runnerDir(id)).filePath(QStringLiteral("runner.json")));
    const bool written = record.open(QIODevice::WriteOnly) && record.write(QJsonDocument(next).toJson()) > 0 && record.commit();
    if (!written) {
        // The record still names the copy the rollback replaced, which the swap above moved to
        // `old`: swap the two back so status() and the folders agree again.
        const bool putBack = swapDirectories(app, old, parking);
        return refuse(putBack ? QStringLiteral("Could not record the rollback of %1, so the version it had is still installed.").arg(spec->name)
                              : QStringLiteral("Could not record the rollback of %1, and its two copies could not be put back in order; install the version you want again.")
                                    .arg(spec->name));
    }
    if (restoredSpec && !storedKey.isEmpty()) {
        m_custom.insert_or_assign(id, *restoredSpec);
        m_settings->setCustomRunner(storedKey, restoredEntry);
        emit catalogChanged(id);
    }
    QFile::remove(RunnerInstall::failurePath(id));
    m_errors.remove(id);
    m_sizes.remove(id);
    emit changed(id);
    emit stateChanged(id);
    return true;
}

bool RunnerManager::hasInstall(const QString& id) const { return !installRecord(id).isEmpty(); }

bool RunnerManager::isKnownVersion(const RunnerSpec& spec, const QString& version) const
{
    if (version.isEmpty() || spec.isBrokenVersion(version))
        return false; // a repair never puts a broken version back
    if (spec.pinnedVersion().compare(version, Qt::CaseInsensitive) == 0)
        return true;
    // A custom runner only ever installs the commit it was imported at: an answer an earlier launcher
    // cached for it must not make a repair or a rebuild pick that commit with the tree pin cleared.
    if (spec.custom)
        return false;
    const RunnerUpdate::Entry entry = m_updates->entry(spec.id);
    if (spec.install == RunnerSpec::Install::BuildFromSource)
        return entry.kind == RunnerUpdate::Kind::Commit && !entry.commit.isEmpty()
               && (entry.commit.startsWith(version, Qt::CaseInsensitive) || version.startsWith(entry.commit, Qt::CaseInsensitive));
    return !entry.version().isEmpty() && entry.version().compare(version, Qt::CaseInsensitive) == 0;
}

bool RunnerManager::specForVersion(const RunnerSpec& spec, const QString& version, RunnerSpec* out) const
{
    if (!isKnownVersion(spec, version))
        return false;
    *out = spec.pinnedVersion().compare(version, Qt::CaseInsensitive) == 0 ? spec : updateSpec(spec);
    return true;
}

bool RunnerManager::checkForUpdates()
{
    QList<const RunnerSpec*> installed;
    for (const RunnerSpec* runner : specs()) {
        // A runner the user added is the exact commit they imported: its build scripts, pre-cache
        // commands and CLI contract were read from that commit, so a newer upstream commit is never
        // offered for it (target() refuses one too, for a cache written before this rule).
        if (runner->shipsWithLauncher() || runner->custom || runner->repo.isEmpty() || !hasInstall(runner->id))
            continue;
        installed << runner;
    }
    return m_updates->check(installed);
}

RunnerUpdate& RunnerManager::updates() const { return *m_updates; }

bool RunnerManager::refreshCatalog(bool thenCheckUpdates)
{
    if (m_catalog->fetching())
        return false;
    m_checkAfterCatalog = thenCheckUpdates;
    return m_catalog->fetch(m_settings ? m_settings->runnerCatalogUrls() : RunnerCatalog::defaultUrls());
}

bool RunnerManager::isRunnable(const QString& id) const
{
    const Status s = status(id);
    return s.state == State::BuiltIn || ((s.state == State::Installed || s.state == State::UpdateAvailable) && QFileInfo::exists(s.executable));
}

QString RunnerManager::mustUpdateReason(const RunnerSpec& spec, const Status& status)
{
    return QStringLiteral("%1 %2 is a broken version that cannot run games as meant. Update it to %3 on the Runners page. Nothing was started.")
        .arg(spec.name, status.installedVersion, status.updateVersion.isEmpty() ? spec.pinnedVersion() : status.updateVersion);
}

bool RunnerManager::isInstallable(const QString& id) const
{
    if (isRunnable(id))
        return true;
    const RunnerSpec* spec = this->spec(id);
    return spec && spec->isPinned() && spec->replacedBy.isEmpty();
}

QString RunnerManager::busyId() const
{
    return m_task ? m_taskId : QString();
}

bool RunnerManager::install(const QString& id, QString* error, std::function<void()> starting)
{
    return installVersion(id, installRecord(id).value(QLatin1String("version")).toString(), error, std::move(starting));
}

bool RunnerManager::installConfirmed(const QString& id, const Status& confirmed, QString* error, std::function<void()> starting)
{
    const Status now = status(id);
    if (now.updateVersion != confirmed.updateVersion || now.updateFromUpstream != confirmed.updateFromUpstream
        || now.updateVerified != confirmed.updateVerified || now.repairVersion != confirmed.repairVersion
        || now.repairVerified != confirmed.repairVerified) {
        if (error)
            *error = QStringLiteral("The update changed since this window opened. Close it and choose Update again to see what will be installed.");
        return false;
    }
    return install(id, error, std::move(starting));
}

bool RunnerManager::installVersion(const QString& id, const QString& installedVersion, QString* error, std::function<void()> starting)
{
    auto refuse = [error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return refuse(QStringLiteral("That runner is not in the list any more."));
    if (spec->shipsWithLauncher())
        return refuse(QStringLiteral("%1 comes with the launcher and has nothing to install.").arg(spec->name));
    if (!spec->replacedBy.isEmpty()) {
        const RunnerSpec* successor = this->spec(spec->replacedBy);
        return refuse(QStringLiteral("%1 can no longer be installed: %2 replaces it.").arg(spec->name, successor ? successor->name : spec->replacedBy));
    }
    // A rebuild installs the folder as it is now, not as it was at import.
    std::optional<StagedCustom> contractStaged;
    if (spec->isLocal()) {
        contractStaged = refreshLocalContract(id);
        spec = this->spec(id);
        if (!spec || spec->shipsWithLauncher())
            return refuse(QStringLiteral("That runner is not in the list any more."));
    }
    const Target want = target(*spec, installedVersion);
    if (!spec->isPinned() && !want.upstream)
        return refuse(QStringLiteral("%1 is not available yet: no release is pinned for this launcher version.").arg(spec->name));
    RunnerSpec chosen;
    if (want.upstream) {
        chosen = updateSpec(*spec);
    } else if (!installedVersion.isEmpty() && specForVersion(*spec, installedVersion, &chosen)) {
        // a repair or a rebuild keeps the version the copy has when this launcher can make it again,
        // so a copy newer than the pin is not silently replaced by it
    } else {
        chosen = *spec;
    }
    if (contractStaged)
        watchCustomReplacement(*contractStaged);
    if (!startInstall(id, chosen, error, std::move(starting))) {
        if (contractStaged) {
            disconnect(m_customWatch);
            restoreCustomReplacement(*contractStaged);
        }
        return false;
    }
    return true;
}

bool RunnerManager::installChosen(const QString& id, const RunnerUpdate::Entry& version, QString* error)
{
    auto refuse = [error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return refuse(QStringLiteral("That runner is not in the list any more."));
    if (spec->shipsWithLauncher())
        return refuse(QStringLiteral("%1 comes with the launcher and has nothing to install.").arg(spec->name));
    if (spec->custom)
        return refuse(QStringLiteral("%1 is a runner you added, so it stays at the commit you imported.").arg(spec->name));
    if (!spec->replacedBy.isEmpty()) {
        const RunnerSpec* successor = this->spec(spec->replacedBy);
        return refuse(QStringLiteral("%1 can no longer be installed: %2 replaces it.").arg(spec->name, successor ? successor->name : spec->replacedBy));
    }
    if (version.version().isEmpty())
        return refuse(QStringLiteral("That version of %1 cannot be installed from here.").arg(spec->name));
    return startInstall(id, specForEntry(*spec, version), error);
}

RunnerSpec RunnerManager::specForEntry(const RunnerSpec& spec, const RunnerUpdate::Entry& version) const
{
    RunnerSpec chosen = spec;
    if (version.kind == RunnerUpdate::Kind::Commit) {
        chosen.commit = version.commit;
        // the tree of a commit upstream has moved to is not pinned here; the commit id itself is checked
        chosen.tree.clear();
        return chosen;
    }
    chosen.releaseTag = version.tag;
    chosen.assetName = version.assetName;
    chosen.assetUrl = version.assetUrl;
    // empty when the release published no digest: the dialog says Unverified and the install unpacks
    // and checks the program before it replaces anything
    chosen.assetSha256 = version.sha256;
    // with nothing to check a copy against, the release comes only from where it was found
    if (chosen.assetSha256.isEmpty())
        chosen.mirrors.clear();
    // the pinned release's per-file hashes belong to that release, not to another one
    chosen.fileSha256.clear();
    return chosen;
}

bool RunnerManager::startInstall(const QString& id, const RunnerSpec& chosen, QString* error, std::function<void()> starting)
{
    auto refuse = [error](const QString& why) {
        if (error)
            *error = why;
        return false;
    };
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return refuse(QStringLiteral("That runner is not in the list any more."));
    if (spec->shipsWithLauncher())
        return refuse(QStringLiteral("%1 comes with the launcher and has nothing to install.").arg(spec->name));
    if (spec->custom && m_inUse) {
        if (const QString busy = m_inUse(id); !busy.isEmpty())
            return refuse(busy);
    }
    if (m_task) {
        const RunnerSpec* busy = this->spec(m_taskId);
        return refuse(QStringLiteral("%1 is installing; wait for it or cancel it first.").arg(busy ? busy->name : m_taskId));
    }
    if (m_move || m_removing.contains(id))
        return refuse(busyReason(id));
    m_errors.remove(id);
    m_taskId = id;
    m_task = new RunnerInstall(chosen, this);
    connect(m_task, &RunnerInstall::progressChanged, this, [this, id] { emit changed(id); });
    connect(m_task, &RunnerInstall::finished, this, [this, id](bool ok, const QString& why) {
        // stopping it ourselves is not a failure: nothing to remember, and the status that follows is
        // the one the runner had before (NotInstalled, or the installed version with its update)
        const bool cancelled = m_task && m_task->cancelled();
        if (!ok && !cancelled)
            m_errors.insert(id, why);
        m_task->deleteLater();
        m_task.clear();
        m_taskId.clear();
        m_sizes.remove(id);
        if (ok) {
            const RunnerSpec* installed = this->spec(id);
            if (installed && installed->custom) {
                m_installedCustom.insert(id);
                if (m_settings)
                    m_settings->markCustomRunnerInstalled(installed->settingsKey());
            }
        }
        if (m_rebuild && m_rebuild->id == id) {
            const Rebuild rebuild = *m_rebuild;
            m_rebuild.reset();
            if (ok) {
                bool carried = true;
                if (const RunnerSpec* now = this->spec(id))
                    carried = RunnerInstall::copyPlacedRuntime(*now, rebuild.oldInstallDir);
                // a copy that did not land leaves the old folder alone: it still has the only copy
                if (carried)
                    QThreadPool::globalInstance()->start([dir = rebuild.oldDir] { QDir(dir).removeRecursively(); });
            } else {
                // the old copy still works: keep running it from where it was
                m_settings->setRunnerLocation(id, rebuild.previous);
                if (!cancelled)
                    m_errors.insert(id, QStringLiteral("%1 It still runs from %2.").arg(why, QDir::toNativeSeparators(rebuild.oldDir)));
            }
            emit relocated(id, ok, ok || cancelled ? QString() : m_errors.value(id));
        }
        emit changed(id);
        emit stateChanged(id);
        emit installFinished(id, ok, why);
    });
    if (starting)
        starting();
    m_task->start();
    emit changed(id);
    emit stateChanged(id);
    return true;
}

void RunnerManager::cancel()
{
    if (m_task)
        m_task->cancel();
}

bool RunnerManager::uninstall(const QString& id, QString* error)
{
    const RunnerSpec* spec = this->spec(id);
    if (!spec || spec->shipsWithLauncher()) {
        if (error)
            *error = spec ? QStringLiteral("%1 comes with the launcher and cannot be uninstalled here.").arg(spec->name)
                          : QStringLiteral("That runner is not in the list any more.");
        return false;
    }
    if (const QString busy = busyReason(id); !busy.isEmpty()) {
        if (error)
            *error = busy;
        return false;
    }
    m_errors.remove(id);
    m_sizes.remove(id);
    m_removing.insert(id);
    emit changed(id);
    emit stateChanged(id);
    // a built runner's folder holds its whole build: delete it off the UI thread. The install record
    // goes last, so a file in use leaves it behind with the rest: status() reads a record whose program
    // is gone as Failed with the folder named, and the card offers Install over it and Uninstall again.
    const QPointer<RunnerManager> self = this;
    QThreadPool::globalInstance()->start([self, id, dir = Paths::runnerDir(id), name = spec->name] {
        bool ok = true;
        QDir d(dir);
        for (const QFileInfo& fi : d.entryInfoList(QDir::AllEntries | QDir::NoDotAndDotDot | QDir::Hidden | QDir::System)) {
            if (fi.fileName() == QLatin1String("runner.json"))
                continue;
            ok = (fi.isDir() && !fi.isSymLink() ? QDir(fi.absoluteFilePath()).removeRecursively() : QFile::remove(fi.absoluteFilePath())) && ok;
        }
        ok = ok && d.removeRecursively();
        const QString why = ok ? QString() : QStringLiteral("Some files of %1 are in use; stop it and try again.").arg(name);
        QMetaObject::invokeMethod(qApp, [self, id, ok, why] {
            if (!self)
                return;
            self->m_removing.remove(id);
            self->m_sizes.remove(id);
            emit self->changed(id);
            emit self->stateChanged(id);
            emit self->uninstalled(id, ok, why);
        });
    });
    return true;
}

bool RunnerManager::removeCustomRunner(QString id, const QString& fallbackRunner, QString* error)
{
    // id is owned, not a caller's reference: every card and every signal carries `spec->id`, which the
    // erase below frees
    auto refuse = [this, id, error](const QString& why) {
        if (error)
            *error = why;
        emit customRunnerRemoved(id, false, why);
        return false;
    };
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return refuse(QStringLiteral("That runner is not in the list any more."));
    if (!spec->custom)
        return refuse(QStringLiteral("%1 comes with XSEmu Launcher's list; only a runner you added yourself can be removed.").arg(spec->name));
    if (!m_settings)
        return refuse(QStringLiteral("Removing a runner needs the launcher settings."));
    if (const QString busy = busyReason(id); !busy.isEmpty())
        return refuse(busy);
    const QString fallback = fallbackRunner == id || !this->spec(fallbackRunner) ? QString() : fallbackRunner;
    // the settings go first: each write reaches the pages through applyLocations() while the runner is
    // still known, and the catalogue signal that follows a moment later takes the card away
    m_settings->removeCustomRunner(spec->settingsKey(), id, fallback);
    m_custom.erase(id);
    m_installedCustom.remove(id);
    m_errors.remove(id);
    m_sizes.remove(id);
    emit catalogChanged(id);
    emit changed(id);
    emit stateChanged(id);
    emit customRunnerRemoved(id, true, {});
    return true;
}

bool RunnerManager::locate(const QString& id, const QString& folder, QString* error)
{
    auto refuse = [this, id, error](const QString& why) {
        if (error)
            *error = why;
        // what the card shows beside Locate: the picker has no dialog of its own to put it in
        emit relocated(id, false, why);
        return false;
    };
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return refuse(QStringLiteral("That runner is not in the list any more."));
    if (!spec->custom)
        return refuse(QStringLiteral("%1 is not a runner you added; use Change location to move it.").arg(spec->name));
    if (!m_settings)
        return refuse(QStringLiteral("Finding a runner needs the launcher settings."));
    if (const QString busy = busyReason(id); !busy.isEmpty())
        return refuse(busy);
    const QString picked = clean(folder);
    if (picked.isEmpty() || !QDir::isAbsolutePath(picked))
        return refuse(QStringLiteral("Pick the folder %1 is in now.").arg(spec->name));
    if (!QFileInfo(picked).isDir())
        return refuse(QStringLiteral("%1 is not a folder any more.").arg(QDir::toNativeSeparators(picked)));
    const QString record = QStringLiteral("runner.json");
    QString dir = picked;
    if (!QFileInfo::exists(QDir(picked).filePath(record))) {
        // the folder that holds the runner, not the runner's own folder
        const QString nested = QDir(picked).filePath(id);
        if (QFileInfo::exists(QDir(nested).filePath(record)))
            dir = nested;
        else
            return refuse(QStringLiteral("%1 does not hold %2's files (no %3). Pick the folder you moved them to.").arg(QDir::toNativeSeparators(picked), spec->name, record));
    }
    if (QFileInfo(dir).fileName().compare(id, kPathCase) != 0)
        return refuse(QStringLiteral("%1 holds %2's files but is not named %3. Rename it to %3, then locate it again.")
                          .arg(QDir::toNativeSeparators(dir), spec->name, id));
    const QJsonObject recordJson = readJson(QDir(dir).filePath(QStringLiteral("runner.json")));
    const QString executable = recordJson.value(QStringLiteral("executable")).toString();
    if (executable.isEmpty())
        return refuse(QStringLiteral("%1's install record in %2 does not name its program. Pick the folder that holds the whole install.")
                          .arg(spec->name, QDir::toNativeSeparators(dir)));
    // point the entry there, then let status() say whether the copy is whole; a moved folder that lost
    // files is no better than the missing one, and leaving it would take Locate away
    const QString previous = m_settings->runnerLocations().value(id);
    setLocation(id, QFileInfo(dir).absolutePath());
    if (!QFileInfo(status(id).executable).isFile()) {
        setLocation(id, previous);
        return refuse(QStringLiteral("%1's copy in %2 is incomplete: %3 is missing. Pick the folder that holds the whole install.")
                          .arg(spec->name, QDir::toNativeSeparators(dir), executable));
    }
    m_installedCustom.insert(id);
    m_settings->markCustomRunnerInstalled(spec->settingsKey());
    m_sizes.remove(id);
    emit changed(id);
    emit stateChanged(id);
    emit relocated(id, true, {});
    return true;
}

void RunnerManager::simulateForScreenshot(const QString& id, const Status& status)
{
    m_simulated.insert(id, status);
    emit changed(id);
    emit stateChanged(id);
}

qint64 RunnerManager::installedBytes(const QString& id)
{
    const RunnerSpec* spec = this->spec(id);
    if (!spec || spec->shipsWithLauncher())
        return 0;
    if (const auto it = m_sizes.constFind(id); it != m_sizes.constEnd())
        return *it;
    m_sizes.insert(id, -1);
    const QString dir = spec->installDir();
    const QPointer<RunnerManager> self = this;
    QThreadPool::globalInstance()->start([self, id, dir] {
        qint64 total = 0;
        QDirIterator it(dir, QDir::Files | QDir::Hidden | QDir::NoSymLinks, QDirIterator::Subdirectories);
        while (it.hasNext()) {
            it.next();
            total += it.fileInfo().size();
        }
        QMetaObject::invokeMethod(qApp, [self, id, total] {
            if (!self || self->m_sizes.value(id, 0) != -1)
                return;
            self->m_sizes.insert(id, total);
            emit self->changed(id);
        });
    });
    return -1;
}

QDateTime RunnerManager::installedAt(const QString& id) const
{
    return QDateTime::fromString(installRecord(id).value(QLatin1String("installedAt")).toString(), Qt::ISODate).toLocalTime();
}

QString RunnerManager::installLogPath(const QString& id) const { return RunnerInstall::logPath(id); }

QString RunnerManager::cachePath(const QString& id) const
{
    const RunnerSpec* spec = this->spec(id);
    if (!spec)
        return {};
    if (spec->speaksCoreProtocol())
        return Paths::dxilCacheDir();
    return spec->resolvedCacheDir();
}
