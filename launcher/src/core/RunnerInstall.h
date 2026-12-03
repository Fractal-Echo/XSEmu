#pragma once

#include "RunnerManager.h"

#include <QCryptographicHash>
#include <QFile>
#include <QObject>
#include <QPointer>
#include <QProcessEnvironment>

#include <functional>

class ProcessTree;
class QNetworkAccessManager;
class QNetworkReply;

// One install or update of a third-party runner, step by step, every process hidden:
//   release asset: download (SHA-256 checked) -> unpack -> swap into place
//   source:        toolchain bootstrap -> fetch the pinned commit (each remote, then each mirror, in
//                  turn until one has it, its commit and tree ids checked) -> build steps -> swap into place
//   source archive: toolchain bootstrap -> download (SHA-256 checked) -> unpack -> build steps -> swap
// A download is taken from the runner's own home, else from each of its mirrors in turn
// (RunnerSpec::downloadUrls), every one held to the same SHA-256; runner.json's "source" names who
// served the copy.
// The new copy is assembled in <runner>\staging and only replaces <runner>\app when every step
// succeeded, so a cancelled or failed update leaves the installed version working. Each run writes
// <runner>\install.log; a failed run also leaves <runner>\install-failed.json with the reason, so the
// failure survives a restart (RunnerManager::status), and a successful one removes it.
class RunnerInstall : public QObject {
    Q_OBJECT
public:
    RunnerInstall(const RunnerSpec& spec, QObject* parent = nullptr);
    ~RunnerInstall() override;

    void start();
    void cancel();
    RunnerManager::Progress progress() const { return m_progress; }
    // A person stopped this install (cancel()): finished(false, "Cancelled.") follows, but it is not a
    // failure and nothing is recorded as one.
    bool cancelled() const { return m_cancelled; }

    // A download is tried this many times in all, so a dropped connection costs a retry rather than the
    // whole install; a SHA-256 that does not match is never retried.
    static constexpr int kDownloadAttempts = 3;

    // The unpack command for an archive (Windows: the system tar.exe, which reads zip; elsewhere
    // unzip for .zip and tar for the rest), tested.
    static QStringList unpackCommand(const QString& archive, const QString& intoDir);
    // The program a step runs, found on the PATH the step gets (env), not the launcher's: Windows looks
    // a bare name up on the parent's PATH, which lacks the Rust the install bootstrapped. Unchanged when
    // it is already a path or is not found there.
    static QString resolveProgram(const QString& program, const QProcessEnvironment& env);
    // <runner>\install.log (the last run) and <runner>\install-failed.json (the last run failed).
    static QString logPath(const QString& id);
    static QString failurePath(const QString& id);
    // Copies the Direct3D 12 runtime the user placed beside the program (the spec's runtimeFile) from
    // an old program folder into the spec's current one, unless the new copy ships it already: the
    // file is theirs, and neither a reinstall nor a rebuild elsewhere should take it away. The old
    // folder keeps its copy, because the replaced program is kept for a rollback. False when a copy
    // failed, so the caller can leave the old folder alone rather than delete the only copy.
    static bool copyPlacedRuntime(const RunnerSpec& spec, const QString& oldInstallDir);
    // Puts the runtime back from the copy kept for a rollback (<installDir>.old) when the installed
    // copy lost it: an update from before the carry, a crash between the swap and the copy, or a
    // deleted file. Warm-up and launch call this before refusing on a missing runtime, so the repair
    // is silent and offline. True when the runtime is in place afterwards; when false the caller
    // keeps its missing-runtime message.
    static bool ensurePlacedRuntime(const RunnerSpec& spec);

signals:
    void progressChanged();
    void finished(bool ok, const QString& error);

private:
    struct Step {
        QString name;
        std::function<void()> run;
    };
    void next();
    void fail(const QString& error);
    void setStep(const QString& detail = {});
    // Fetch url to the file to. When keepExisting is set, a file that appears at to while the
    // download runs (e.g. tables the user placed into their own source folder) is kept as is:
    // the download is discarded instead of replacing it. Applies to the first attempt and to
    // resumed retries alike, since both land in the same completion handler.
    void download(const QString& url, const QString& to, const QString& sha256, int attempt = 0, bool keepExisting = false,
                  std::function<void(bool)> then = {});
    // then (when set) gets whether it exited 0 instead of the run going on or failing
    void runProcess(const QStringList& command, const QString& workDir, const QString& parser, std::function<void(bool)> then = {});
    // The pinned asset or source archive from the first of the spec's homes (RunnerSpec::downloadUrls)
    // that serves it whole with the pinned SHA-256; the install fails with every home's reason.
    void downloadPinned(const QString& to, int home = 0, QStringList refused = {});
    void fetchFrom(const QString& src, int remote, QStringList refused);
    // Why the checkout's commit or tree is not the pinned one (empty: it is).
    QString pinMismatch(const QString& src, const QString& rev);
    void ensureGit();
    void ensureMsvc();
    void ensureRust();
    void finishWithRuntime(const QString& stagingDir);
    void fetchNugetRuntime(const QString& stagingDir);
    void finishInstall(const QString& appDir);
    void log(const QString& line);

    RunnerSpec m_spec;
    QString m_dir;
    QList<Step> m_steps;
    int m_index = -1;
    RunnerManager::Progress m_progress;
    QNetworkAccessManager* m_net = nullptr;
    QPointer<QNetworkReply> m_reply;
    QFile m_file;
    QFile m_log; // <runner>\install.log: every step, command and output line of this run
    QCryptographicHash m_hash{QCryptographicHash::Sha256};
    QPointer<ProcessTree> m_process;
    QProcessEnvironment m_env;
    QString m_lastLine;
    QString m_tail; // the last few KB the build printed, to explain a failure
    QString m_git = QStringLiteral("git");
    QString m_downloadError; // why the last download failed
    QString m_source;        // who served the pinned asset or commit (RunnerSpec::labelFor), for the install record
    bool m_cancelled = false;
    bool m_done = false;
};
