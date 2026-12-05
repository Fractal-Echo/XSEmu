#pragma once

#include "Runner.h"
#include "RunnerCatalog.h"
#include "RunnerUpdate.h"

#include <QDateTime>
#include <QHash>
#include <QObject>
#include <QPointer>
#include <QSet>

#include <functional>
#include <map>
#include <optional>

class AppSettings;
class QJsonObject;
class RunnerInstall;
class RunnerUpdate;

// What is installed under runners\<id>\ (Paths::runnerDir: %LOCALAPPDATA%\XSEmu\runners by default,
// or where the user put the Runners folder or moved one runner) and the actions on it. One install,
// update or move runs at a time; an install is a RunnerInstall task whose progress the UI shows and
// can cancel.
//
//   RunnerManager& m = services.runners;
//   if (m.status(id).state == RunnerManager::State::NotInstalled) m.install(id);
//   connect(&m, &RunnerManager::changed, this, [&](const QString& id) { refresh(m.status(id)); });
class RunnerManager : public QObject {
    Q_OBJECT
public:
    // Missing: a user-added runner that finished an install once and whose folder is gone now (the user
    // deleted or moved it). Its entry and everything pointing at it are still the settings'.
    enum class State { BuiltIn, Unavailable, NotInstalled, Installing, Moving, Uninstalling, Installed, UpdateAvailable, Failed, Missing };

    struct Progress {
        QString step;      // "Downloading", "Checking the download", "Unpacking", "Building", "Moving"...
        int stepIndex = 0; // 1-based
        int stepCount = 0;
        qint64 done = -1;  // within the step; -1: unknown (indeterminate)
        qint64 total = -1;
        bool bytes = false; // done/total are bytes
        QString detail;    // the last line or item the step reported; Moving: the folder it moves to
        int phase = 0;     // 0 download (and toolchains), 1 unpack or build, 2 install
        QDateTime startedAt;
    };

    struct Status {
        State state = State::NotInstalled;
        QString installedVersion; // what runner.json says is installed
        // who served it (RunnerSpec::labelFor): its own forge, or the mirror the install fell back to;
        // empty for a copy installed before the launcher wrote it
        QString installedFrom;
        QString pinnedVersion;    // what the curated list pins
        QString executable;       // absolute path of the installed program; empty when not installed
        Progress progress;        // Installing, Moving
        QString error;            // why the last install stopped (Failed, or a failed update of an installed copy)
        // What Update would install, when it is more than the installed copy has: a release tag, or
        // "commit 1a2b3c4". Empty when nothing newer is known (the catalog's pin, or an upstream result
        // from RunnerUpdate); state is UpdateAvailable exactly when this is not empty.
        QString updateVersion;
        bool updateFromUpstream = false; // a newer release or commit from the runner's own repository
        bool updateVerified = true;      // the release published a SHA-256 (a commit id is its own check)
        // The installed version is one the catalog lists as broken (RunnerSpec::brokenVersions): Play and
        // Warm-up refuse it, and updateVersion is what replaces it.
        bool mustUpdate = false;
        // A repair installs the version a left-over copy already has, when that is newer than the pin
        // and this launcher can make it again; empty when a repair takes the pin.
        QString repairVersion;
        bool repairVerified = true;
        // The copy kept from before the last install, for one-click rollback; empty when there is none.
        QString previousVersion;
        QDateTime updateCheckedAt;       // the last clean upstream check, for the page's small line
        bool updateCheckFailed = false;  // that check could not ask everyone; said quietly
    };

    explicit RunnerManager(QObject* parent = nullptr);
    ~RunnerManager() override;

    // The folders the user chose (AppSettings::runnersFolder, runnerLocations) decide where runners
    // live (Paths), now and whenever they change. Without settings, runners stay where Paths says.
    void setSettings(AppSettings* settings);
    // Why a runner is in use outside this manager (a game or a pre-cache running with it); empty: not.
    void setInUseCheck(std::function<QString(const QString& id)> check);

    const RunnerSpec* spec(const QString& id) const;
    QList<const RunnerSpec*> specs() const;
    // The runner games use when they choose none: the stored default while it names a runner in the
    // list, else the first runnable one (one nothing replaced before one something did). Empty when no
    // runner is runnable: the player has to pick one. A stored id no runner has (a removed Core) stays
    // stored; it is passed over here.
    QString defaultRunner(const AppSettings& settings) const;
    // The runner this game runs with: its own choice while it names a runner in the list, else
    // defaultRunner(). Empty: none, so nothing can start until the player picks one.
    QString runnerFor(const AppSettings& settings, const QString& titleId) const;
    bool buildCustom(const QString& repo, const QJsonObject& source, QString* error);
    bool buildCustomLocal(const QString& name, const QString& dir, const QJsonObject& source, QString* error);
    // Change a local runner's description shown on its card; empty restores the stock line.
    bool setCustomSummary(const QString& id, const QString& summary, QString* error = nullptr);

    Status status(const QString& id) const;
    bool isRunnable(const QString& id) const; // built in, or installed (an update may be pending)
    // Why Play and Warm-up refuse a copy at a broken version (Status::mustUpdate), as one sentence.
    static QString mustUpdateReason(const RunnerSpec& spec, const Status& status);
    // True when the runner's folder holds an install record: what an update check asks about.
    bool hasInstall(const QString& id) const;
    // Installed or installable now: what the recommendation may pick.
    bool isInstallable(const QString& id) const;
    QString busyId() const; // the runner being installed, or empty
    // Why the runner's files can't be moved or deleted now (installing or building, being moved or
    // uninstalled, running a game or a pre-cache), or empty.
    QString busyReason(const QString& id) const;

    // What upstream has for the installed runners: the newest release, or the newest commit on the
    // default branch. One pass, one request per installed runner, cached with its time; false when a
    // pass is already running or nothing is installed. Never downloads or installs anything.
    bool checkForUpdates();
    RunnerUpdate& updates() const; // the cached results, the last check time, and the quiet failure

    // Fetch the runner list (AppSettings::runnerCatalogUrls: runners/catalog.json on main, raw, else
    // through GitHub's API, unless the settings name another address). A usable answer becomes the list (RunnerCatalog.h) and emits catalogChanged
    // for each runner it may have changed; catalogStatusChanged follows every start and end. With
    // thenCheckUpdates the installed runners' repositories are asked next (checkForUpdates), against the
    // list just fetched, whether or not the fetch worked. False when a fetch is running or the address
    // is refused (catalogFetch().error() says why).
    bool refreshCatalog(bool thenCheckUpdates = false);
    const RunnerCatalogFetch& catalogFetch() const { return *m_catalog; }

    // Install, or update to the newest version there is: the catalog's pin, or a newer release or
    // commit the update check found. Returns false with *error when it cannot start now. `starting`
    // runs once the install is accepted, immediately before its first step: a synchronous failure
    // reports installFinished inside this call, so a caller that records the install for its progress
    // UI does it here, not after the call returns.
    bool install(const QString& id, QString* error = nullptr, std::function<void()> starting = {});
    // Install exactly the update a confirmation showed (Status::updateVersion and its verification).
    // Refused with *error when a check found something else meanwhile, so a dialog cannot confirm one
    // release and install another; the caller asks again with the new state.
    bool installConfirmed(const QString& id, const Status& confirmed, QString* error = nullptr,
                          std::function<void()> starting = {});
    // Install the version a picker listed, exactly as listed: its release asset and digest, or its
    // commit. A deliberate choice, so an older version may be picked; the confirmation says so. The
    // copy installed before it is kept for rollback().
    bool installChosen(const QString& id, const RunnerUpdate::Entry& version, QString* error = nullptr);
    // Put the copy kept from before the last install back (the last two versions swap places), so a
    // bad update or a version picked by mistake is one click away from working again.
    bool rollback(const QString& id, QString* error = nullptr);
    void cancel();
    // Delete the runner's folder on a worker thread (state Uninstalling meanwhile; uninstalled()
    // follows). Refused with *error while busyReason() says why, a running game or pre-cache included.
    bool uninstall(const QString& id, QString* error = nullptr);

    // Forget a user-added runner: its AppSettings entry, its location and switches, a default that
    // named it (which becomes fallbackRunner) and the games that chose it. Its files stay on disk: the
    // user may have moved the folder somewhere. Refused for a built-in or curated runner and while
    // busyReason() says why. customRunnerRemoved() follows.
    bool removeCustomRunner(QString id, const QString& fallbackRunner, QString* error = nullptr);
    // Point a user-added runner whose folder is gone at where the user moved it: folder is either its
    // own folder (it holds runner.json) or the folder that now holds it. Returns false with *error
    // when there is no install there; the entry then stays as it was.
    bool locate(const QString& id, const QString& folder, QString* error = nullptr);

    // The folder that holds the runner's own folder (Paths::runnerLocation).
    QString location(const QString& id) const;
    enum class Relocation { Move, Rebuild };
    // Keep the runner in <folder>\<id> from now on: its checkout, build folder, program, data and cache.
    // Move copies its folder there (a rename on the same drive), checks file count, sizes and the
    // program, then deletes the old folder; the state is Moving meanwhile and relocated() follows.
    // Rebuild installs afresh there and deletes the old folder once that succeeds; if it fails the
    // runner stays where it was. Refuses with *error while busyReason() says why.
    bool relocate(const QString& id, const QString& folder, Relocation how, QString* error = nullptr);
    // Change the Runners folder (empty: the default). Runners already kept in the current one stay
    // there; Change location moves them. Refused while an install or move runs (they use it).
    bool setRunnersFolder(const QString& folder, QString* error = nullptr);
    // Move from into to as relocate does, on the calling thread: rename when allowed, else copy and
    // verify (file count, total bytes, and the program exeRel, relative to from), then delete from.
    // *note says what was left behind when the old folder could not be deleted.
    static bool moveFolder(const QString& from, const QString& to, const QString& exeRel, QString* error, QString* note,
                           const std::function<void(qint64 done, qint64 total)>& progress = {}, bool allowRename = true);

    QString cachePath(const QString& id) const;
    // Bytes the installed copy takes on disk (its install dir), measured on a worker thread: -1 until
    // the measurement lands and changed(id) follows; 0 for the built-in runner.
    qint64 installedBytes(const QString& id);
    QDateTime installedAt(const QString& id) const;

    // Screenshot fixtures only: report this status for the runner instead of the real one.
    void simulateForScreenshot(const QString& id, const Status& status);

    QString installLogPath(const QString& id) const; // <runner>\install.log of the last install run

signals:
    void catalogChanged(const QString& id);
    // Anything about the runner changed, install and move progress included.
    void changed(const QString& id);
    // Its install state may have changed (an install or move started or ended, an uninstall, a new
    // location): what pages that only show Installed or not follow, without a refresh per progress line.
    void stateChanged(const QString& id);
    void installFinished(const QString& id, bool ok, const QString& error);
    // A runner update check started, found something, failed quietly, or ended: what the Runners page
    // and every card showing Update follow.
    void updatesChanged();
    // A runner list fetch started or ended (Runners::catalogState, catalogFetch()).
    void catalogStatusChanged();
    // A relocate() or locate() ended; note or error says what to tell the user (empty when there is nothing).
    void relocated(const QString& id, bool ok, const QString& message);
    // An uninstall() ended; error says what is left when files were in use.
    void uninstalled(const QString& id, bool ok, const QString& error);
    // A removeCustomRunner() ended: the entry is gone from the launcher's settings (ok), or error says
    // why it stayed. Nothing on disk was touched either way.
    void customRunnerRemoved(const QString& id, bool ok, const QString& error);

private:
    // What an install would take now. The pin unless a newer release or commit is cached: upstream
    // results only ever replace the pin when they are newer, so a check can never offer a downgrade.
    struct Target {
        bool upstream = false;
        QString version;   // what the card shows; empty: the installed copy is current
        bool verified = true;
    };
    Target target(const RunnerSpec& spec, const QString& installed) const;
    // The spec with the cached upstream release or commit where the pin would be.
    RunnerSpec updateSpec(const RunnerSpec& spec) const;
    // True when this launcher can install this exact version again: the pin, or the release or commit
    // the update check cached for it.
    bool isKnownVersion(const RunnerSpec& spec, const QString& version) const;
    // The spec that installs this exact version again (a repair and a rebuild keep what is installed,
    // even when it is newer than the pin): false when this launcher cannot make it again.
    bool specForVersion(const RunnerSpec& spec, const QString& version, RunnerSpec* out) const;
    // The spec that installs one listed version: its asset, digest and tag, or its commit.
    RunnerSpec specForEntry(const RunnerSpec& spec, const RunnerUpdate::Entry& version) const;
    // The busy checks and RunnerInstall wiring shared by every install path.
    bool startInstall(const QString& id, const RunnerSpec& chosen, QString* error,
                      std::function<void()> starting = {});
    // install(), resolved against installedVersion rather than the record where it now lives.
    bool installVersion(const QString& id, const QString& installedVersion, QString* error,
                        std::function<void()> starting = {});
    // A custom runner's entry before a replacement: restoring it when the build fails or is
    // cancelled keeps the working copy's spec, so the old program never runs with new flags.
    struct StagedCustom {
        QString id;
        QString key; // as stored in AppSettings::customRunners
        std::optional<RunnerSpec> previousSpec;
        QVariantMap previousSettings;
        bool hadSettings = false;
    };
    StagedCustom stageCustomReplacement(const QString& id, const QString& key);
    void restoreCustomReplacement(const StagedCustom& staged);
    // Roll the entry above back on this install's failure or cancellation (single-shot).
    void watchCustomReplacement(const StagedCustom& staged);
    // A local runner's CLI contract re-read from its folder: the stored entry and the
    // in-memory spec updated when it changed. The staged previous state lets the caller
    // roll back on install failure; nullopt when nothing changed or the folder is unreadable
    // (the install's own source check then reports it).
    std::optional<StagedCustom> refreshLocalContract(const QString& id);

    void applyLocations();
    void setLocation(const QString& id, const QString& folder);
    void finishMove(bool ok, const QString& message);

    // A pointer that clears itself: the destructor rolls a move-and-rebuild back through the settings,
    // and that must not depend on `Services` destroying its settings after this manager.
    QPointer<AppSettings> m_settings;
    std::map<QString, RunnerSpec> m_custom;
    QSet<QString> m_installedCustom; // user-added runners that have finished an install once
    std::function<QString(const QString&)> m_inUse;
    RunnerUpdate* m_updates = nullptr;
    RunnerCatalogFetch* m_catalog = nullptr;
    bool m_checkAfterCatalog = false;
    QPointer<RunnerInstall> m_task;
    QString m_taskId;
    QMetaObject::Connection m_customWatch; // single-shot restore of a replaced custom entry
    QHash<QString, QString> m_errors;
    QHash<QString, Status> m_simulated;
    QHash<QString, qint64> m_sizes; // -1 while measuring
    struct Move {
        QString id;
        QString folder; // the new location
        QString to;     // <folder>\<id>
        qint64 done = 0;
        qint64 total = -1;
        QDateTime startedAt;
    };
    std::optional<Move> m_move;
    struct Rebuild {
        QString id;
        QString previous;         // the location setting before (empty: the Runners folder)
        QString oldDir;           // the runner's folder before
        QString oldInstallDir;    // its program folder before (...\bin or ...\app), where a placed runtime lives
        QString installedVersion; // what the copy being rebuilt is, so the rebuild does not fall back to the pin
    };
    std::optional<Rebuild> m_rebuild;
    QSet<QString> m_removing; // being uninstalled
};
