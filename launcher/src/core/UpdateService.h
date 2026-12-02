#pragma once

#include "Release.h"

#include <QDateTime>
#include <QObject>
#include <QString>
#include <QStringList>
#include <QUrl>

#include <atomic>
#include <functional>

class AppSettings;
class ProcessGate;
class QThread;

// Updates of the launcher from the releases of zortos293/XSEmu. A release publishes
// xsemu-manifest.json with the launcher's entry: a version, one asset and its SHA-256. An update
// replaces the launcher's own files and restarts it. A manifest from an older release may also carry
// a "core" entry; it is ignored.
//
// Safety rules it enforces: nothing downloads or replaces anything while a game or a warm-up runs
// (ProcessGate), the asset is checked against its SHA-256 before it is used, and the updater script
// keeps the previous launcher files until the new launcher has started.
//
//   connect(&updates, &UpdateService::changed, this, [&]{ show(updates.status()); });
//   updates.check(true);           // asynchronously; changed() follows
//   updates.install();
class UpdateService : public QObject {
    Q_OBJECT
public:
    static constexpr const char* kRepository = "zortos293/XSEmu";
    static constexpr const char* kApiReleases = "https://api.github.com/repos/zortos293/XSEmu/releases?per_page=20";
    static constexpr const char* kManifestAsset = "xsemu-manifest.json";
    static constexpr const char* kUpdateDir = "update";

    enum class State {
        Idle,        // nothing asked yet
        Checking,
        Downloading, // an install
        Applying,    // unpacking, checking, putting it in place
        UpToDate,
        Available,
        Failed,
    };

    struct Status {
        State state = State::Idle;
        QString message;   // one line: what the section shows
        QString error;     // why it failed
        QString launcherVersion;
        bool launcherUpdate = false;
        ReleaseInfo release;   // the newest release that offers an update
        qint64 done = -1;      // bytes, while downloading
        qint64 total = -1;
        QDateTime checkedAt;
        bool busy() const { return state == State::Checking || state == State::Downloading || state == State::Applying; }
        bool updateAvailable() const { return launcherUpdate; }
    };

    // One HTTPS GET into memory, and one into a file. The defaults use Qt Network on the calling
    // (worker) thread; tests replace them so a check and an install run against local files.
    using Fetch = std::function<QByteArray(const QUrl&, QString* error, int timeoutMs)>;
    using Download = std::function<bool(const QUrl&, const QString& file, const std::function<bool(qint64, qint64)>& progress, QString* error)>;

    explicit UpdateService(AppSettings& settings, ProcessGate& gate, QObject* parent = nullptr);
    ~UpdateService() override;

    // The folder it works in: the launcher's own. Defaults to Paths.
    void setAppDir(const QString& appDir);
    QString appDir() const { return m_appDir; }
    void setTransport(Fetch fetch, Download download);
    // How the updater script starts once the new launcher is staged. The default runs it with
    // PowerShell, which is why the launcher replaces itself on Windows only; tests replace it so an
    // install runs to the end on any system without starting anything.
    using StartUpdater = std::function<bool(const QStringList& arguments)>;
    void setUpdaterStart(StartUpdater start) { m_startUpdater = std::move(start); }

    Status status() const { return m_status; }
    QString launcherVersion() const;      // XSEMU_VERSION
    // Whether this build may replace itself with a release. A build from source (the CI launcher, a
    // local one) carries a version no release knows, so offering the newest tag would nag on every
    // check and install a downgrade; it says so instead.
    bool releasedBuild() const { return m_released; }
    // What a build from source says instead of offering its own release, in one sentence both the
    // live check and the screenshot fixtures use.
    QString builtFromSourceNote() const;
    void setReleasedBuild(bool released) { m_released = released; } // tests, and the screenshot lever

    // Why an install cannot start now (a game or a warm-up running, no update found, a read-only
    // install), or empty. A check needs none of this.
    bool canInstall(QString* why = nullptr) const;
    void check(bool manual = true);
    void install();
    void cancel();

    // A test lever for the released build, read from XSEMU_UPDATE_TEST once at start: "install" takes
    // the launcher update a check finds. It exists so the release's self-update can be tested end to
    // end on a machine nobody is clicking at; it is unreachable from the UI, does nothing unless the
    // variable is set, and records every step in update-test.log beside the settings.
    void armTestLever(const QString& lever);

    // Re-read the installed version (no network).
    void refresh();

    // Screenshot fixtures only: show this status instead of the real one until refresh() is asked to
    // take it back (a screenshot state needs an update available without a network).
    void simulateForScreenshot(const Status& status);

signals:
    void changed();
    // A launcher update is staged and its updater script is running: quit so the script can replace
    // the launcher's files and start it again.
    void launcherUpdateReady();

private:
    // What the worker may read: QSettings belongs to the main thread.
    struct CheckInputs {
        QString launcher;
        bool prereleases = false;
    };

    void startWorker(std::function<void()> job);
    void releaseGate();
    void post(std::function<void()> f);
    void finishFailed(const QString& error);
    void setState(State state, const QString& message);

    void runCheck(const CheckInputs& in);
    void runInstall(const ReleasePart& releasePart);
    void stepTestInstall();
    void noteTestLever(const QString& line);
    QString writeUpdaterScript(QString* error) const;

    AppSettings& m_settings;
    ProcessGate& m_gate;
    QString m_appDir;
    Fetch m_fetch;
    Download m_download;
    StartUpdater m_startUpdater;
    Status m_status;
    bool m_manual = false;
    bool m_simulated = false;
    QString m_testLever;
    bool m_testInstalledLauncher = false;
    QThread* m_thread = nullptr;
    std::atomic<bool> m_cancel{false};
    bool m_released =
#ifdef XSEMU_RELEASED
        XSEMU_RELEASED != 0;
#else
        false;
#endif

};
