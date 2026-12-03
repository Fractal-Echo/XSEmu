#include "RunnerInstall.h"

#include "CustomRunner.h"
#include "Toolchains.h"
#include "Paths.h"
#include "ProcessTree.h"
#include "ProgressParsers.h"

#ifdef Q_OS_WIN
#include <windows.h>
#else
#include <unistd.h>
#endif

#include <QCryptographicHash>
#include <QDateTime>
#include <QDir>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonObject>
#include <QNetworkAccessManager>
#include <QNetworkReply>
#include <QProcess>
#include <QSaveFile>
#include <QStandardPaths>
#include <QTimer>

namespace {

// Microsoft's D3D12 Agility SDK 1.614.1, the copy VIctory-NVIDIA's own getter pins. Forks without a
// getter still need it on Windows 10; the launcher checks both the package and the extracted DLL.
constexpr const char* kD3d12Version = "1.614.1";
constexpr const char* kD3d12PackageSha256 = "9880AA91602DD51DD6CF7911A2BCA7A2323513B15338573CDE014B3356EEAFF2";
constexpr const char* kD3d12CoreSha256 = "8A23D826B25B4329522FF451CB52B7F2B34D7F2913CFEB878371CE8BD765FE2D";

QString exe(const QString& name)
{
#ifdef Q_OS_WIN
    return name + QStringLiteral(".exe");
#else
    return name;
#endif
}

// Moves a file into place only while nothing is there, in one step the file system checks: a file that
// appears at the destination first is never replaced. Both paths are on the same volume.
bool moveWithoutReplacing(const QString& from, const QString& to)
{
#ifdef Q_OS_WIN
    return MoveFileExW(reinterpret_cast<const wchar_t*>(QDir::toNativeSeparators(from).utf16()),
                       reinterpret_cast<const wchar_t*>(QDir::toNativeSeparators(to).utf16()), 0);
#else
    const QByteArray source = QFile::encodeName(from);
    if (::link(source.constData(), QFile::encodeName(to).constData()) != 0)
        return false;
    ::unlink(source.constData());
    return true;
#endif
}

}

RunnerInstall::RunnerInstall(const RunnerSpec& spec, QObject* parent)
    : QObject(parent)
    , m_spec(spec)
    , m_dir(Paths::runnerDir(spec.id))
    , m_net(new QNetworkAccessManager(this))
    , m_env(QProcessEnvironment::systemEnvironment())
{
    if (spec.custom) {
        QProcessEnvironment build;
        for (const QString& key : {QStringLiteral("PATH"), QStringLiteral("SystemRoot"), QStringLiteral("SystemDrive"), QStringLiteral("ComSpec"),
                                   QStringLiteral("PATHEXT"), QStringLiteral("TEMP"), QStringLiteral("TMP"), QStringLiteral("LOCALAPPDATA"), QStringLiteral("APPDATA"),
                                   QStringLiteral("USERPROFILE"), QStringLiteral("HOME"), QStringLiteral("ProgramData"), QStringLiteral("ProgramFiles"),
                                   QStringLiteral("ProgramFiles(x86)"), QStringLiteral("NUMBER_OF_PROCESSORS"), QStringLiteral("LIB"), QStringLiteral("LIBPATH"),
                                   QStringLiteral("INCLUDE"), QStringLiteral("VCINSTALLDIR"), QStringLiteral("VSINSTALLDIR"), QStringLiteral("WindowsSdkDir"),
                                   QStringLiteral("WindowsSDKVersion")}) {
            if (m_env.contains(key))
                build.insert(key, m_env.value(key));
        }
        build.insert(QStringLiteral("GIT_TERMINAL_PROMPT"), QStringLiteral("0"));
        build.insert(QStringLiteral("GIT_CONFIG_NOSYSTEM"), QStringLiteral("1"));
#ifdef Q_OS_WIN
        build.insert(QStringLiteral("GIT_CONFIG_GLOBAL"), QStringLiteral("NUL"));
#else
        build.insert(QStringLiteral("GIT_CONFIG_GLOBAL"), QStringLiteral("/dev/null"));
#endif
        build.insert(QStringLiteral("GIT_ALLOW_PROTOCOL"), QStringLiteral("https"));
        m_env = build;
    }
    const QString staging = QDir(m_dir).filePath(QStringLiteral("staging"));
    if (spec.install == RunnerSpec::Install::ReleaseAsset) {
        if (spec.assetName.endsWith(QLatin1String(".exe"), Qt::CaseInsensitive)) {
            m_steps << Step{QStringLiteral("Downloading"), [this, staging] {
                                if (!QDir(staging).removeRecursively()) {
                                    fail(QStringLiteral("Could not clear the staging folder for %1.").arg(m_spec.name));
                                    return;
                                }
                                downloadPinned(QDir(staging).filePath(m_spec.assetName));
                            }};
        } else {
            const QString archive = QDir(m_dir).filePath(QStringLiteral("download/") + spec.assetName);
            m_steps << Step{QStringLiteral("Downloading"), [this, archive] { downloadPinned(archive); }};
            m_steps << Step{QStringLiteral("Unpacking"), [this, archive, staging] {
                                QDir(staging).removeRecursively();
                                QDir().mkpath(staging);
                                runProcess(unpackCommand(archive, staging), m_dir, {});
                            }};
        }
        m_steps << Step{QStringLiteral("Finishing"), [this, staging] { finishWithRuntime(staging); }};
    } else {
        for (const QString& tool : spec.toolchains) {
            if (tool == QLatin1String("git"))
                m_steps << Step{QStringLiteral("Checking Git"), [this] { ensureGit(); }};
            else if (tool == QLatin1String("msvc"))
                m_steps << Step{QStringLiteral("Checking the C++ build tools"), [this] { ensureMsvc(); }};
            else if (tool == QLatin1String("rust"))
                m_steps << Step{QStringLiteral("Setting up Rust"), [this] { ensureRust(); }};
        }
        const bool isLocal = m_spec.isLocal();
        const QString src = isLocal ? m_spec.localSource : m_spec.checkoutDir();
        if (isLocal) {
            m_steps << Step{QStringLiteral("Checking the local source"), [this, src] {
                                if (!QDir(src).exists()) {
                                    fail(QStringLiteral("The local folder %1 is missing.").arg(QDir::toNativeSeparators(src)));
                                    return;
                                }
                                next();
                            }};
        } else {
            if (spec.buildsFromArchive()) {
                // download() deletes an archive whose SHA-256 is not the pin and stops the install, so
                // nothing is unpacked or built from it; the source is unpacked afresh for every build
                const QString archive = QDir(m_dir).filePath(QStringLiteral("download/") + spec.assetName);
                m_steps << Step{QStringLiteral("Fetching the source"), [this, archive] { downloadPinned(archive); }};
                m_steps << Step{QStringLiteral("Unpacking"), [this, archive, src] {
                                    if (!QDir(src).removeRecursively() || !QDir().mkpath(src)) {
                                        fail(QStringLiteral("Could not clear the source folder for %1.").arg(m_spec.name));
                                        return;
                                    }
                                    runProcess(unpackCommand(archive, src), m_dir, {});
                                }};
            } else {
                m_steps << Step{QStringLiteral("Fetching the source"), [this, src] {
                                    QDir().mkpath(src);
                                    if (QFileInfo::exists(QDir(src).filePath(QStringLiteral(".git")))) {
                                        next();
                                        return;
                                    }
                                    runProcess({m_git, QStringLiteral("-c"), QStringLiteral("init.defaultBranch=main"), QStringLiteral("init"), QStringLiteral("-q"), QStringLiteral(".")}, src, {});
                                }};
                m_steps << Step{QStringLiteral("Fetching the source"), [this, src] { fetchFrom(src, 0, {}); }};
                if (spec.custom)
                    m_steps << Step{QStringLiteral("Cleaning the source checkout"), [this, src] {
                                        runProcess({m_git, QStringLiteral("clean"), QStringLiteral("-ffdx")}, src, {});
                                    }};
                m_steps << Step{QStringLiteral("Fetching the source"), [this, src] {
                                    runProcess({m_git, QStringLiteral("checkout"), QStringLiteral("-q"), QStringLiteral("--force"), QStringLiteral("--detach"), m_spec.commit}, src, {}, [this, src](bool ok) {
                                        if (!ok) {
                                            fail(QStringLiteral("git could not check out %1: %2").arg(m_spec.commit.left(7), m_lastLine.left(200)));
                                            return;
                                        }
                                        if (const QString why = pinMismatch(src, QStringLiteral("HEAD")); !why.isEmpty()) {
                                            fail(QStringLiteral("The checkout is not the pinned source: %1.").arg(why));
                                            return;
                                        }
                                        next();
                                    });
                                }};
            }
        }
        for (const RunnerSpec::Fetch& fetch : spec.fetches)
            // Fetches land inside the source tree, which for a local folder is the user's own
            // checkout: never replace a file that appeared there while the download ran.
            m_steps << Step{QStringLiteral("Fetching the source"), [this, src, fetch] { download(fetch.url, QDir(src).filePath(fetch.to), fetch.sha256, 0, true); }};
        // the previous program goes first, so a build cargo takes for fresh never passes it off as this one
        if (spec.custom || spec.buildsFromArchive())
            m_steps << Step{QStringLiteral("Building"), [this] {
                                for (const auto& [built, name] : m_spec.artifacts) {
                                    const QString artifact = QDir(m_spec.targetDir()).filePath(built);
                                    if (QFileInfo::exists(artifact) && !QFile::remove(artifact)) {
                                        fail(QStringLiteral("Could not clear the previous build output."));
                                        return;
                                    }
                                }
                                next();
                            }};
        for (const QStringList& cmd : spec.buildSteps)
            m_steps << Step{QStringLiteral("Building"), [this, cmd, src] {
                                QDir().mkpath(m_spec.targetDir());
                                m_env.insert(QStringLiteral("CARGO_TARGET_DIR"), QDir::toNativeSeparators(m_spec.targetDir()));
                                runProcess(RunnerSpec::expand(cmd, {{QStringLiteral("targetDir"), m_spec.targetDir()}}), src, QStringLiteral("cargo"));
                            }};
        m_steps << Step{QStringLiteral("Finishing"), [this, staging] {
                            QDir(staging).removeRecursively();
                            QDir().mkpath(staging);
                            for (const auto& [built, name] : m_spec.artifacts) {
                                const QString artifact = QDir(m_spec.targetDir()).filePath(built);
                                if (m_spec.custom && !CustomRunner::isWindowsExecutable(artifact)) {
                                    fail(QStringLiteral("The build did not produce a 64-bit Windows executable at %1.").arg(built));
                                    return;
                                }
                                if (!QFile::copy(artifact, QDir(staging).filePath(name))) {
                                    fail(QStringLiteral("The build finished but %1 is missing.").arg(built));
                                    return;
                                }
                            }
                            finishWithRuntime(staging);
                        }};
    }
}

RunnerInstall::~RunnerInstall()
{
    if (m_reply)
        m_reply->abort();
}

// files are unpacked with the time they are written, not the archive's: a source archive older than
// the last build would otherwise look unchanged to cargo, which would keep that build's crates
QStringList RunnerInstall::unpackCommand(const QString& archive, const QString& intoDir)
{
#ifdef Q_OS_WIN
    const QString tar = QDir(qEnvironmentVariable("SystemRoot", QStringLiteral("C:\\Windows"))).filePath(QStringLiteral("System32/tar.exe"));
    return {QDir::toNativeSeparators(tar), QStringLiteral("-m"), QStringLiteral("-xf"), QDir::toNativeSeparators(archive), QStringLiteral("-C"), QDir::toNativeSeparators(intoDir)};
#else
    if (archive.endsWith(QLatin1String(".zip"), Qt::CaseInsensitive))
        return {QStringLiteral("unzip"), QStringLiteral("-q"), QStringLiteral("-o"), QStringLiteral("-DD"), archive, QStringLiteral("-d"), intoDir};
    return {QStringLiteral("tar"), QStringLiteral("-m"), QStringLiteral("-xf"), archive, QStringLiteral("-C"), intoDir};
#endif
}

void RunnerInstall::start()
{
    QDir().mkpath(m_dir);
    m_log.setFileName(logPath(m_spec.id));
    if (m_log.open(QIODevice::WriteOnly | QIODevice::Truncate | QIODevice::Text))
        log(QStringLiteral("%1 %2, %3, into %4").arg(m_spec.name, m_spec.pinnedVersion(), QDateTime::currentDateTime().toString(Qt::ISODate), QDir::toNativeSeparators(m_dir)));
    next();
}

QString RunnerInstall::logPath(const QString& id) { return QDir(Paths::runnerDir(id)).filePath(QStringLiteral("install.log")); }
QString RunnerInstall::failurePath(const QString& id) { return QDir(Paths::runnerDir(id)).filePath(QStringLiteral("install-failed.json")); }

void RunnerInstall::log(const QString& line)
{
    if (!m_log.isOpen())
        return;
    m_log.write(RunnerSpec::forPeople(line).toUtf8());
    if (!line.endsWith(QLatin1Char('\n')))
        m_log.write("\n");
    m_log.flush();
}

void RunnerInstall::cancel()
{
    if (m_done)
        return;
    m_cancelled = true;
    if (m_reply)
        m_reply->abort();
    if (m_process)
        m_process->killTree();
    fail(QStringLiteral("Cancelled."));
}

void RunnerInstall::next()
{
    if (m_done || m_cancelled)
        return;
    ++m_index;
    if (m_index >= m_steps.size()) {
        m_done = true;
        log(QStringLiteral("Installed %1 at %2").arg(m_spec.pinnedVersion(), QDir::toNativeSeparators(m_spec.installDir())));
        m_log.close();
        emit finished(true, {});
        return;
    }
    const QDateTime started = m_progress.startedAt.isValid() ? m_progress.startedAt : QDateTime::currentDateTime();
    m_progress = {};
    m_progress.startedAt = started;
    m_progress.step = m_steps[m_index].name;
    const QString& n = m_progress.step;
    m_progress.phase = n == QLatin1String("Finishing") ? 2
                       : (n == QLatin1String("Unpacking") || n == QLatin1String("Building")) ? 1
                                                                                              : 0;
    m_progress.stepIndex = m_index + 1;
    m_progress.stepCount = int(m_steps.size());
    emit progressChanged();
    log(QStringLiteral("== %1 (%2 of %3)").arg(m_progress.step).arg(m_progress.stepIndex).arg(m_progress.stepCount));
    m_steps[m_index].run();
}

void RunnerInstall::fail(const QString& reason)
{
    if (m_done)
        return;
    const QString error = RunnerSpec::forPeople(reason);
    m_done = true;
    if (m_process && m_process->state() != QProcess::NotRunning)
        m_process->killTree();
    m_file.close();
    QDir(QDir(m_dir).filePath(QStringLiteral("staging"))).removeRecursively();
    log(QStringLiteral("%1: %2").arg(m_cancelled ? QStringLiteral("Install cancelled") : QStringLiteral("Install failed"), error));
    m_log.close();
    // Stopping an install is not a failure: with no record, the runner reads afterwards as it did before
    // (not installed, or installed at the version it has), also after a restart.
    if (!m_cancelled) {
        QSaveFile record(failurePath(m_spec.id));
        if (record.open(QIODevice::WriteOnly)) {
            record.write(QJsonDocument(QJsonObject{{QStringLiteral("error"), error},
                                                   {QStringLiteral("at"), QDateTime::currentDateTimeUtc().toString(Qt::ISODate)}})
                             .toJson());
            record.commit();
        }
    }
    emit finished(false, error);
}

void RunnerInstall::setStep(const QString& detail)
{
    m_progress.detail = detail;
    emit progressChanged();
}

void RunnerInstall::download(const QString& url, const QString& to, const QString& sha256, int attempt, bool keepExisting,
                             std::function<void(bool)> then)
{
    QDir().mkpath(QFileInfo(to).absolutePath());
    m_file.setFileName(to + QStringLiteral(".part"));
    if (!m_file.open(QIODevice::WriteOnly | QIODevice::Truncate)) {
        fail(QStringLiteral("Cannot write %1: %2").arg(QDir::toNativeSeparators(m_file.fileName()), m_file.errorString()));
        return;
    }
    m_hash.reset();
    log(QStringLiteral("GET %1%2").arg(url, attempt > 0 ? QStringLiteral(" (attempt %1)").arg(attempt + 1) : QString()));
    m_progress.bytes = true;
    setStep(QUrl(url).fileName());
    QNetworkRequest req{QUrl(url)};
    req.setHeader(QNetworkRequest::UserAgentHeader, QStringLiteral("XSEmuLauncher"));
    req.setAttribute(QNetworkRequest::RedirectPolicyAttribute, QNetworkRequest::NoLessSafeRedirectPolicy);
    // a home that stops sending (a blocked host drops the packets) fails, so the next home is asked
    req.setTransferTimeout(30000);
    m_reply = m_net->get(req);
    // the reply the callbacks below belong to: m_reply may be cleared (finished) or replaced before a
    // queued readyRead arrives, and the file is closed by then
    QNetworkReply* const reply = m_reply;
    const auto store = [this](const QByteArray& bytes, bool complete) {
        if (m_file.write(bytes) != bytes.size() || (complete && !m_file.flush())) {
            fail(QStringLiteral("Cannot write %1: %2").arg(QDir::toNativeSeparators(m_file.fileName()), m_file.errorString()));
            return false;
        }
        m_hash.addData(bytes);
        return true;
    };
    connect(reply, &QNetworkReply::readyRead, this, [this, reply, store] {
        if (m_cancelled || m_done)
            return;
        store(reply->readAll(), false);
    });
    connect(reply, &QNetworkReply::downloadProgress, this, [this](qint64 got, qint64 total) {
        if (m_done)
            return;
        m_progress.done = got;
        m_progress.total = total > 0 ? total : -1;
        emit progressChanged();
    });
    const auto succeeded = [this, then] {
        if (then)
            then(true);
        else
            next();
    };
    const auto failed = [this, then](const QString& why) {
        m_downloadError = why;
        if (then) {
            log(why);
            then(false);
        } else {
            fail(why);
        }
    };
    connect(reply, &QNetworkReply::finished, this, [this, reply, to, sha256, url, attempt, keepExisting, store, succeeded, failed, then] {
        m_reply.clear();
        reply->deleteLater();
        if (m_cancelled || m_done)
            return;
        if (reply->error() != QNetworkReply::NoError) {
            m_file.close();
            const QString why = reply->errorString();
            // a server that answered "not here" (404, 451, 403) says the same the next time: only a
            // dropped connection, a timeout, a 5xx, 408 or 429 is worth another attempt
            const int status = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
            const bool refused = status >= 400 && status < 500 && status != 408 && status != 429;
            if (attempt + 1 < kDownloadAttempts && !refused) {
                log(QStringLiteral("The download from %1 failed (%2); trying again").arg(url, why));
                QTimer::singleShot(1000 * (attempt + 1), this, [this, url, to, sha256, attempt, keepExisting, then] {
                    if (!m_cancelled && !m_done)
                        download(url, to, sha256, attempt + 1, keepExisting, then);
                });
                return;
            }
            failed(QStringLiteral("The download from %1 failed: %2").arg(QUrl(url).host().isEmpty() ? url : QUrl(url).host(), why));
            return;
        }
        if (!store(reply->readAll(), true))
            return;
        m_file.close();
        const QString got = QString::fromLatin1(m_hash.result().toHex());
        if (!sha256.isEmpty() && got != sha256.toLower()) {
            QFile::remove(m_file.fileName());
            failed(QStringLiteral("The download did not match the pinned SHA-256 (expected %1, got %2), so it was deleted.").arg(sha256.left(12), got.left(12)));
            return;
        }
        if (keepExisting) {
            // A file that appeared at any point during the download is preserved instead of
            // removed. The part file lives next to the destination, hence on the same volume.
            if (moveWithoutReplacing(m_file.fileName(), to)) {
                succeeded();
                return;
            }
            if (QFileInfo::exists(to)) {
                log(QStringLiteral("%1 appeared during the download; keeping it instead of the download.").arg(QDir::toNativeSeparators(to)));
                QFile::remove(m_file.fileName());
                succeeded();
                return;
            }
            failed(QStringLiteral("Cannot move the download into place."));
            return;
        }
        QFile::remove(to);
        if (!QFile::rename(m_file.fileName(), to)) {
            failed(QStringLiteral("Cannot move the download into place."));
            return;
        }
        succeeded();
    });
}

void RunnerInstall::downloadPinned(const QString& to, int home, QStringList refused)
{
    const QStringList urls = m_spec.downloadUrls();
    if (home >= urls.size()) {
        fail(refused.size() == 1 ? refused.first()
                                 : QStringLiteral("No source gave %1 %2: %3").arg(m_spec.name, m_spec.pinnedVersion(), refused.join(QStringLiteral("; "))));
        return;
    }
    const QString url = urls.at(home);
    if (home > 0)
        log(QStringLiteral("Trying the next source of %1: %2").arg(m_spec.name, m_spec.labelFor(url)));
    m_downloadError.clear();
    download(url, to, m_spec.assetSha256, 0, false, [this, to, home, refused, url](bool ok) {
        if (ok) {
            m_source = m_spec.labelFor(url);
            next();
            return;
        }
        downloadPinned(to, home + 1, refused + QStringList{m_downloadError});
    });
}

// git fetch --depth 1 <remote> <pin>; a host that refuses a commit it does not advertise gets its HEAD
// fetched instead. Either way FETCH_HEAD must be the pinned commit with the pinned tree, else the
// next remote is tried.
void RunnerInstall::fetchFrom(const QString& src, int remote, QStringList refused)
{
    const QStringList urls = m_spec.fetchUrls();
    if (remote >= urls.size()) {
        fail(QStringLiteral("No source had %1 %2: %3").arg(m_spec.name, m_spec.commit.left(7), refused.join(QStringLiteral("; "))));
        return;
    }
    const QString url = urls.at(remote);
    const QStringList fetch = {m_git, QStringLiteral("fetch"), QStringLiteral("--progress"), QStringLiteral("--no-tags"),
                               QStringLiteral("--depth"), QStringLiteral("1"), url};
    const auto check = [this, src, remote, refused, url] {
        const QString why = pinMismatch(src, QStringLiteral("FETCH_HEAD"));
        if (why.isEmpty()) {
            m_source = m_spec.labelFor(url);
            next();
            return;
        }
        log(QStringLiteral("Refused %1: %2").arg(url, why));
        fetchFrom(src, remote + 1, refused + QStringList{QStringLiteral("%1 %2").arg(url, why)});
    };
    runProcess(fetch + QStringList{m_spec.commit}, src, QStringLiteral("git"), [this, src, remote, refused, url, fetch, check](bool ok) {
        if (ok) {
            check();
            return;
        }
        log(QStringLiteral("%1 did not give %2; fetching its HEAD to check").arg(url, m_spec.commit.left(7)));
        runProcess(fetch + QStringList{QStringLiteral("HEAD")}, src, QStringLiteral("git"), [this, src, remote, refused, url, check](bool headOk) {
            if (headOk) {
                check();
                return;
            }
            log(QStringLiteral("Could not fetch from %1").arg(url));
            fetchFrom(src, remote + 1, refused + QStringList{QStringLiteral("%1 could not be fetched").arg(url)});
        });
    });
}

QString RunnerInstall::pinMismatch(const QString& src, const QString& rev)
{
    const auto parse = [this, src](const QString& what) {
        QProcess git;
        git.setWorkingDirectory(src);
        git.setProcessEnvironment(m_env);
        git.start(resolveProgram(m_git, m_env), {QStringLiteral("rev-parse"), QStringLiteral("--verify"), QStringLiteral("-q"), what});
        return git.waitForFinished(30000) && git.exitCode() == 0 ? QString::fromLatin1(git.readAllStandardOutput()).trimmed() : QString();
    };
    const QString commit = parse(rev + QStringLiteral("^0"));
    if (commit != m_spec.commit)
        return QStringLiteral("it has commit %1, not %2").arg(commit.isEmpty() ? QStringLiteral("none") : commit, m_spec.commit);
    if (m_spec.tree.isEmpty())
        return {};
    const QString tree = parse(rev + QStringLiteral(":"));
    if (tree != m_spec.tree)
        return QStringLiteral("commit %1 has tree %2, not %3").arg(commit.left(7), tree.isEmpty() ? QStringLiteral("none") : tree, m_spec.tree);
    return {};
}

void RunnerInstall::runProcess(const QStringList& command, const QString& workDir, const QString& parser, std::function<void(bool)> then)
{
    m_process = new ProcessTree(this);
    m_process->setWorkingDirectory(workDir);
    m_process->setProcessEnvironment(m_env);
    m_process->setProcessChannelMode(QProcess::MergedChannels);
    m_progress.bytes = false;
    connect(m_process, &QProcess::readyReadStandardOutput, this, [this, parser] {
        // git and cargo redraw progress with \r; treat it as a line end
        const QString text = RunnerSpec::forPeople(QString::fromUtf8(m_process->readAllStandardOutput()).replace(QLatin1Char('\r'), QLatin1Char('\n')));
        log(text);
        m_tail = (m_tail + text).right(4000); // what a look at a failure needs, without the whole log
        for (const QString& raw : text.split(QLatin1Char('\n'), Qt::SkipEmptyParts)) {
            const QString line = raw.trimmed();
            if (line.isEmpty())
                continue;
            m_lastLine = line;
            if (!parser.isEmpty()) {
                if (const auto u = ProgressParsers::parse(parser, line)) {
                    if (u->phase == QLatin1String("Compiling") && u->total < 0)
                        m_progress.done = qMax<qint64>(0, m_progress.done) + 1; // crates compiled so far
                    if (u->total > 0) {
                        m_progress.done = u->done;
                        m_progress.total = u->total;
                    }
                    if (!u->detail.isEmpty())
                        m_progress.detail = u->detail;
                    else if (!u->phase.isEmpty())
                        m_progress.detail = u->phase;
                    emit progressChanged();
                    continue;
                }
            }
            setStep(line.left(120));
        }
    });
    connect(m_process, &QProcess::errorOccurred, this, [this, command, workDir](QProcess::ProcessError e) {
        if (e == QProcess::FailedToStart)
            fail(QStringLiteral("Could not start %1 in %2: %3").arg(command.join(QLatin1Char(' ')), QDir::toNativeSeparators(workDir), m_process->errorString()));
    });
    connect(m_process, &QProcess::finished, this, [this, command, then](int code, QProcess::ExitStatus status) {
        m_process->deleteLater();
        if (m_cancelled || m_done)
            return;
        log(QStringLiteral("exit code %1").arg(code));
        if (then) {
            then(status == QProcess::NormalExit && code == 0);
            return;
        }
        if (status != QProcess::NormalExit || code != 0) {
            // a missing toolchain reaches the card as what to install, not as the line cargo printed
            const QString plain = explainBuildFailure(m_tail);
            fail(QStringLiteral("%1 stopped with exit code %2%3").arg(QFileInfo(command.value(0)).fileName()).arg(code)
                     .arg(m_lastLine.isEmpty() ? QStringLiteral(".") : QStringLiteral(": ") + m_lastLine.left(200))
                 + (plain.isEmpty() ? QString() : QLatin1Char(' ') + plain));
            return;
        }
        next();
    });
    log(QStringLiteral("$ %1  (in %2)").arg(command.join(QLatin1Char(' ')), QDir::toNativeSeparators(workDir)));
    m_process->startTree(resolveProgram(command.value(0), m_env), command.mid(1));
}

QString RunnerInstall::resolveProgram(const QString& program, const QProcessEnvironment& env)
{
    if (program.isEmpty() || program.contains(QLatin1Char('/')) || program.contains(QLatin1Char('\\')))
        return program;
    const QStringList path = env.value(QStringLiteral("PATH")).split(QDir::listSeparator(), Qt::SkipEmptyParts);
    const QString found = QStandardPaths::findExecutable(program, path);
    return found.isEmpty() ? program : found;
}

void RunnerInstall::ensureGit()
{
    m_git = QStandardPaths::findExecutable(QStringLiteral("git"));
    if (!m_git.isEmpty()) {
        next();
        return;
    }
#ifdef Q_OS_WIN
    const QString winget = QStandardPaths::findExecutable(QStringLiteral("winget"));
    if (!winget.isEmpty()) {
        m_steps.insert(m_index + 1, Step{QStringLiteral("Checking Git"), [this] {
                                            const QString programs = qEnvironmentVariable("ProgramFiles", QStringLiteral("C:/Program Files"));
                                            m_git = QDir(programs).filePath(QStringLiteral("Git/cmd/git.exe"));
                                            if (QFileInfo::exists(m_git))
                                                next();
                                            else
                                                fail(QStringLiteral("Git was installed but cannot be found; restart the launcher and try again."));
                                        }});
        setStep(QStringLiteral("Installing Git with winget"));
        runProcess({winget, QStringLiteral("install"), QStringLiteral("--id"), QStringLiteral("Git.Git"), QStringLiteral("-e"), QStringLiteral("--silent"),
                    QStringLiteral("--accept-package-agreements"), QStringLiteral("--accept-source-agreements")},
                   m_dir, {});
        return;
    }
#endif
    fail(QStringLiteral("%1 is built from source and needs Git. Install Git, then try again.").arg(m_spec.name));
}

void RunnerInstall::ensureMsvc()
{
#ifdef Q_OS_WIN
    const QString programsX86 = qEnvironmentVariable("ProgramFiles(x86)", QStringLiteral("C:/Program Files (x86)"));
    const QString vswhere = QDir(programsX86).filePath(QStringLiteral("Microsoft Visual Studio/Installer/vswhere.exe"));
    auto installed = [vswhere] {
        if (!QFileInfo::exists(vswhere))
            return false;
        QProcess p;
        p.start(vswhere, {QStringLiteral("-products"), QStringLiteral("*"), QStringLiteral("-requires"),
                          QStringLiteral("Microsoft.VisualStudio.Component.VC.Tools.x86.x64"), QStringLiteral("-property"), QStringLiteral("installationPath")});
        return p.waitForFinished(15000) && !p.readAllStandardOutput().trimmed().isEmpty();
    };
    if (installed()) {
        next();
        return;
    }
    const QString winget = QStandardPaths::findExecutable(QStringLiteral("winget"));
    if (winget.isEmpty()) {
        fail(QStringLiteral("%1 needs the Visual Studio C++ build tools. Install \"Desktop development with C++\" from Visual Studio Build Tools, then try again.").arg(m_spec.name));
        return;
    }
    // Windows may ask once for permission to install them
    setStep(QStringLiteral("Installing the Visual Studio C++ build tools (Windows may ask for permission)"));
    runProcess({winget, QStringLiteral("install"), QStringLiteral("--id"), QStringLiteral("Microsoft.VisualStudio.2022.BuildTools"), QStringLiteral("-e"), QStringLiteral("--silent"),
                QStringLiteral("--accept-package-agreements"), QStringLiteral("--accept-source-agreements"), QStringLiteral("--override"),
                QStringLiteral("--quiet --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended")},
               m_dir, {});
#else
    next();
#endif
}

void RunnerInstall::ensureRust()
{
    const QString home = Paths::toolchainsDir();
    const QString cargoHome = QDir(home).filePath(QStringLiteral("cargo"));
    const QString bin = QDir(cargoHome).filePath(QStringLiteral("bin"));
    const bool haveManagedCargo = QFileInfo::exists(QDir(bin).filePath(exe(QStringLiteral("cargo"))));
    const bool haveSystemCargo = !QStandardPaths::findExecutable(QStringLiteral("cargo")).isEmpty();
    if (m_spec.custom && !haveManagedCargo && haveSystemCargo) {
        m_env.insert(QStringLiteral("CARGO_HOME"), QDir::toNativeSeparators(QDir(m_dir).filePath(QStringLiteral("cargo-home"))));
        next();
        return;
    }
    m_env.insert(QStringLiteral("CARGO_HOME"), QDir::toNativeSeparators(cargoHome));
    m_env.insert(QStringLiteral("RUSTUP_HOME"), QDir::toNativeSeparators(QDir(home).filePath(QStringLiteral("rustup"))));
    m_env.insert(QStringLiteral("PATH"), QDir::toNativeSeparators(bin) + QDir::listSeparator() + m_env.value(QStringLiteral("PATH")));
    // A cargo on PATH is not a Rust this build can use: the build runs with the launcher's own
    // CARGO_HOME and RUSTUP_HOME, so a system rustup shim finds no toolchain there and stops with
    // "run 'rustup default stable'" -- which is how a tester's build of Mandy died while their own
    // Rust worked. So the launcher sets up its own copy whenever it has none, and ignores PATH.
    if (haveManagedCargo) {
        next();
        return;
    }
#ifdef Q_OS_WIN
    const QString triple = QStringLiteral("x86_64-pc-windows-msvc");
#else
    const QString triple = QStringLiteral("x86_64-unknown-linux-gnu");
#endif
    const QString url = QStringLiteral("https://static.rust-lang.org/rustup/dist/%1/%2").arg(triple, exe(QStringLiteral("rustup-init")));
    const QString to = QDir(home).filePath(exe(QStringLiteral("rustup-init")));
    // rustup publishes the SHA-256 of rustup-init next to it
    QNetworkReply* sum = m_net->get(QNetworkRequest(QUrl(url + QStringLiteral(".sha256"))));
    connect(sum, &QNetworkReply::finished, this, [this, sum, url, to] {
        sum->deleteLater();
        if (m_cancelled || m_done)
            return;
        const QString sha = QString::fromLatin1(sum->readAll()).section(QLatin1Char(' '), 0, 0).trimmed();
        if (sum->error() != QNetworkReply::NoError || sha.size() != 64) {
            fail(QStringLiteral("Could not read the checksum of the Rust installer: %1").arg(sum->errorString()));
            return;
        }
        // run rustup-init once the download is in place: insert it as the next step
        m_steps.insert(m_index + 1, Step{QStringLiteral("Setting up Rust"), [this, to] {
                                            QFile::setPermissions(to, QFile::permissions(to) | QFile::ExeOwner);
                                            runProcess({to, QStringLiteral("-y"), QStringLiteral("--no-modify-path"), QStringLiteral("--profile"), QStringLiteral("minimal"),
                                                        QStringLiteral("--default-toolchain"), QStringLiteral("stable")},
                                                       Paths::toolchainsDir(), {});
                                        }});
        download(url, to, sha);
    });
}

bool RunnerInstall::copyPlacedRuntime(const RunnerSpec& spec, const QString& oldInstallDir)
{
    if (spec.runtimeFile.isEmpty())
        return true;
    const QString folder = QFileInfo(spec.runtimeFile).path();
    const QDir from(QDir(oldInstallDir).filePath(folder));
    const QDir to(QDir(spec.installDir()).filePath(folder));
    // a file copy, not a folder rename: the old program folder is kept for a rollback, and the new
    // Runners folder is usually on another drive, where a directory rename fails
    if (!from.exists() || to.exists())
        return true;
    // assembled under another name and renamed into place, so a copy that fails partway never looks
    // finished to the next run
    const QString partial = to.path() + QStringLiteral(".part");
    QDir(partial).removeRecursively();
    bool copied = QDir().mkpath(partial);
    for (const QFileInfo& file : from.entryInfoList(QDir::Files | QDir::Hidden | QDir::System)) {
        if (!copied || !QFile::copy(file.absoluteFilePath(), QDir(partial).filePath(file.fileName())))
            copied = false;
        if (!copied)
            break;
    }
    if (!copied || !QDir().rename(partial, to.path())) {
        QDir(partial).removeRecursively();
        return false;
    }
    return true;
}

bool RunnerInstall::ensurePlacedRuntime(const RunnerSpec& spec)
{
    if (spec.runtimeFile.isEmpty())
        return false;
    const QString placed = QDir(spec.installDir()).filePath(spec.runtimeFile);
    if (QFileInfo::exists(placed))
        return true;
    if (!Runners::onWindows10())
        return false;
    copyPlacedRuntime(spec, spec.installDir() + QStringLiteral(".old"));
    return QFileInfo::exists(placed);
}

void RunnerInstall::fetchNugetRuntime(const QString& stagingDir)
{
    const QString version = QString::fromLatin1(kD3d12Version);
    const QString url = QStringLiteral("https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/%1/microsoft.direct3d.d3d12.%1.nupkg").arg(version);
    const QString archive = QDir(m_dir).filePath(QStringLiteral("download/d3d12.nupkg"));
    const QString unpacked = QDir(m_dir).filePath(QStringLiteral("download/d3d12"));
    log(QStringLiteral("Fetching Microsoft's Direct3D 12 runtime %1 from nuget.org.").arg(version));
    download(url, archive, QString::fromLatin1(kD3d12PackageSha256), 0, false, [this, stagingDir, archive, unpacked](bool ok) {
        const auto finish = [this, stagingDir] { finishInstall(stagingDir); };
        if (!ok) {
            log(QStringLiteral("The Direct3D 12 runtime could not be fetched; place D3D12Core.dll by hand as the card says."));
            finish();
            return;
        }
        QDir(unpacked).removeRecursively();
        if (!QDir().mkpath(unpacked)) {
            log(QStringLiteral("Could not unpack the Direct3D 12 runtime; place D3D12Core.dll by hand."));
            finish();
            return;
        }
        runProcess(unpackCommand(archive, unpacked), m_dir, {}, [this, stagingDir, unpacked, finish](bool unpackedOk) {
            const QString dll = QDir(unpacked).filePath(QStringLiteral("build/native/bin/x64/D3D12Core.dll"));
            QFile file(dll);
            QCryptographicHash hash(QCryptographicHash::Sha256);
            const bool good = unpackedOk && file.open(QIODevice::ReadOnly) && hash.addData(&file)
                              && QString::fromLatin1(hash.result().toHex()).compare(QString::fromLatin1(kD3d12CoreSha256), Qt::CaseInsensitive) == 0;
            if (!good) {
                log(QStringLiteral("The Direct3D 12 runtime in the package did not match the pinned DLL; place D3D12Core.dll by hand."));
                finish();
                return;
            }
            const QString target = QDir(stagingDir).filePath(m_spec.runtimeFile);
            if (!QDir().mkpath(QFileInfo(target).absolutePath()) || !QFile::copy(dll, target))
                log(QStringLiteral("Could not place the Direct3D 12 runtime; put D3D12Core.dll beside the program by hand."));
            finish();
        });
    });
}

void RunnerInstall::finishWithRuntime(const QString& stagingDir)
{
    const QString runtime = QDir(stagingDir).filePath(m_spec.runtimeFile);
    if (!Runners::onWindows10() || m_spec.runtimeFile.isEmpty() || QFileInfo::exists(runtime)
        || QFileInfo::exists(QDir(m_spec.installDir()).filePath(m_spec.runtimeFile))) {
        finishInstall(stagingDir);
        return;
    }
    if (m_spec.runtimeFetchArgs.isEmpty()) {
        if (m_spec.runtimeFetchFromNuget)
            fetchNugetRuntime(stagingDir);
        else
            finishInstall(stagingDir);
        return;
    }
    QString root = stagingDir;
    QString executable = m_spec.executable;
    if (!QFileInfo::exists(QDir(root).filePath(executable))) {
        // A release archive may wrap the program in one top-level folder, as finishInstall allows.
        const QStringList subdirs = QDir(stagingDir).entryList(QDir::Dirs | QDir::NoDotAndDotDot);
        if (subdirs.size() != 1 || !QFileInfo::exists(QDir(stagingDir).filePath(subdirs.first() + QLatin1Char('/') + executable))) {
            finishInstall(stagingDir); // finishInstall reports a malformed release with the usual message
            return;
        }
        root = QDir(stagingDir).filePath(subdirs.first());
        executable = subdirs.first() + QLatin1Char('/') + executable;
    }
    log(QStringLiteral("Fetching the Direct3D 12 runtime the runner needs on Windows 10."));
    QStringList command{QDir(root).filePath(executable)};
    command += m_spec.runtimeFetchArgs;
    runProcess(command, root, {}, [this, stagingDir](bool ok) {
        if (!ok)
            log(QStringLiteral("The Direct3D 12 runtime could not be fetched; place it by hand as the card says."));
        finishInstall(stagingDir);
    });
}

void RunnerInstall::finishInstall(const QString& stagingDir)
{
    const QString app = m_spec.installDir();
    QString executable = m_spec.executable;
    QString root = stagingDir;
    if (!executable.isEmpty() && !QFileInfo::exists(QDir(stagingDir).filePath(executable))) {
        // a release zip often wraps everything in one top-level folder: look one level down
        const QStringList subdirs = QDir(stagingDir).entryList(QDir::Dirs | QDir::NoDotAndDotDot);
        if (subdirs.size() == 1 && QFileInfo::exists(QDir(stagingDir).filePath(subdirs.first() + QLatin1Char('/') + executable))) {
            root = QDir(stagingDir).filePath(subdirs.first());
            executable = subdirs.first() + QLatin1Char('/') + executable;
        } else {
            fail(QStringLiteral("%1 was unpacked but %2 is not in it.").arg(m_spec.name, executable));
            return;
        }
    }
    for (const auto& [file, sha] : m_spec.fileSha256) {
        QFile f(QDir(root).filePath(file));
        QCryptographicHash h(QCryptographicHash::Sha256);
        if (!f.open(QIODevice::ReadOnly) || !h.addData(&f) || QString::fromLatin1(h.result().toHex()) != sha) {
            fail(QStringLiteral("%1 in the download does not match the pinned SHA-256, so it was not installed.").arg(file));
            return;
        }
    }
    for (const auto& [from, to] : m_spec.copyFiles) {
        const QString dst = QDir(root).filePath(to);
        QFile::remove(dst);
        if (!QFile::copy(QDir(root).filePath(from), dst)) {
            fail(QStringLiteral("Cannot copy %1 to %2 inside %3.").arg(from, to, m_spec.name));
            return;
        }
    }
    // The copy being replaced is kept beside the new one, and named in the record, so the Runners
    // page can put it back with one click (RunnerManager::rollback).
    QJsonObject previous;
    {
        QFile f(QDir(m_dir).filePath(QStringLiteral("runner.json")));
        if (f.open(QIODevice::ReadOnly))
            previous = QJsonDocument::fromJson(f.readAll()).object();
    }
    const QString old = app + QStringLiteral(".old");
    QDir(old).removeRecursively();
    if (QFileInfo::exists(app) && !QDir().rename(app, old)) {
        fail(QStringLiteral("The installed %1 is in use; stop it and try again.").arg(m_spec.name));
        return;
    }
    if (!QDir().rename(stagingDir, app)) {
        QDir().rename(old, app);
        fail(QStringLiteral("Cannot move %1 into place.").arg(m_spec.name));
        return;
    }
    if (!copyPlacedRuntime(m_spec, old))
        log(QStringLiteral("%1 could not be copied from the previous copy of %2; place it beside the new copy again.").arg(m_spec.runtimeFile, m_spec.name));
    QFile::setPermissions(QDir(app).filePath(executable), QFile::permissions(QDir(app).filePath(executable)) | QFile::ExeOwner);
    // the install record is what makes the runner Installed: a copy without one is not installed
    QSaveFile f(QDir(m_dir).filePath(QStringLiteral("runner.json")));
    QJsonObject record{{QStringLiteral("id"), m_spec.id},
                       {QStringLiteral("version"), m_spec.pinnedVersion()},
                       {QStringLiteral("executable"), executable},
                       {QStringLiteral("installedAt"), QDateTime::currentDateTimeUtc().toString(Qt::ISODate)}};
    if (!m_source.isEmpty())
        record.insert(QStringLiteral("source"), m_source);
    if (!previous.value(QLatin1String("version")).toString().isEmpty()) {
        record.insert(QStringLiteral("previousVersion"), previous.value(QLatin1String("version")));
        record.insert(QStringLiteral("previousExecutable"), previous.value(QLatin1String("executable")).toString(m_spec.executable));
        // The kept copy's contract, so a rollback restores the flags its program was built with.
        if (previous.contains(QStringLiteral("play")))
            record.insert(QStringLiteral("previousPlay"), previous.value(QStringLiteral("play")));
        if (previous.contains(QStringLiteral("precache")))
            record.insert(QStringLiteral("previousPrecache"), previous.value(QStringLiteral("precache")));
    }
    if (m_spec.custom) {
        // The contract the folder declared when it was built: the load path and rollbacks read
        // it back instead of the import-time values. "precache" is always written (empty means
        // the source defines none), so its absence stays reserved for legacy records.
        const QString contractDir = m_spec.isLocal() ? m_spec.localSource : m_spec.checkoutDir();
        if (const auto contract = CustomRunner::readLocalContract(contractDir)) {
            record.insert(QStringLiteral("play"), contract->play);
            record.insert(QStringLiteral("precache"), contract->precache);
        }
    }
    const bool recorded = f.open(QIODevice::WriteOnly) && f.write(QJsonDocument(record).toJson()) > 0 && f.commit();
    if (!recorded) {
        // put the working copy back: a record that could not be written is not an install
        QDir(app).removeRecursively();
        QDir().rename(old, app);
        fail(QStringLiteral("%1 was built but its install record %2 could not be written: %3").arg(m_spec.name, QDir::toNativeSeparators(f.fileName()), f.errorString()));
        return;
    }
    QFile::remove(failurePath(m_spec.id));
    QDir(QDir(m_dir).filePath(QStringLiteral("download"))).removeRecursively();
    next();
}
