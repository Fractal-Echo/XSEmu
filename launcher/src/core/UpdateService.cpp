#include "UpdateService.h"

#include "AppSettings.h"
#include "Paths.h"
#include "ProcessGate.h"

#include <QCoreApplication>
#include <QDateTime>
#include <QDir>
#include <QDirIterator>
#include <QEventLoop>
#include <QFile>
#include <QFileInfo>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QMetaObject>
#include <QNetworkAccessManager>
#include <QNetworkReply>
#include <QNetworkRequest>
#include <QProcess>
#include <QSaveFile>
#include <QThread>

#include <algorithm>
#include <memory>

namespace {

// An asset download that stops sending data for this long is given up on rather than held forever;
// progress restarts the clock.
constexpr int kAssetStallTimeoutMs = 60000;

// One GET into memory or into a file. GitHub's API wants a User-Agent, and its asset downloads
// redirect to a storage host, so redirects are followed.
bool httpGet(const QUrl& url, const QByteArray& userAgent, QIODevice* sink, QByteArray* body,
             const std::function<bool(qint64, qint64)>& progress, int timeoutMs, QString* error,
             bool* partial = nullptr, bool reload = false)
{
    QNetworkAccessManager nam;
    QNetworkRequest req(url);
    req.setHeader(QNetworkRequest::UserAgentHeader, userAgent);
    req.setRawHeader("Accept", "application/vnd.github+json");
    if (reload)
        req.setRawHeader("Cache-Control", "no-cache");
    req.setAttribute(QNetworkRequest::RedirectPolicyAttribute, QNetworkRequest::NoLessSafeRedirectPolicy);
    if (timeoutMs > 0)
        req.setTransferTimeout(timeoutMs);
    QNetworkReply* reply = nam.get(req);
    QEventLoop loop;
    bool cancelled = false;
    QObject::connect(reply, &QNetworkReply::finished, &loop, &QEventLoop::quit);
    QObject::connect(reply, &QNetworkReply::readyRead, &loop, [reply, sink, body] {
        const QByteArray chunk = reply->readAll();
        if (sink)
            sink->write(chunk);
        else if (body)
            body->append(chunk);
    });
    QObject::connect(reply, &QNetworkReply::downloadProgress, &loop, [&](qint64 done, qint64 total) {
        if (progress && !cancelled && !progress(done, total)) {
            cancelled = true;
            reply->abort();
        }
    });
    loop.exec();
    const QByteArray rest = reply->readAll();
    if (sink)
        sink->write(rest);
    else if (body)
        body->append(rest);
    const QNetworkReply::NetworkError code = reply->error();
    const QString message = reply->errorString();
    const int status = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
    reply->deleteLater();
    if (cancelled) {
        if (error)
            *error = QStringLiteral("cancelled");
        return false;
    }
    if (code != QNetworkReply::NoError) {
        if (error)
            *error = message;
        return false;
    }
    if (sink && status != 200) {
        if (partial)
            *partial = status == 206;
        if (error)
            *error = QStringLiteral("HTTP %1 returned instead of a complete file").arg(status);
        return false;
    }
    return true;
}

QByteArray fetchDefault(const QUrl& url, const QByteArray& userAgent, int timeoutMs, QString* error)
{
    QByteArray body;
    if (!httpGet(url, userAgent, nullptr, &body, {}, timeoutMs, error))
        return {};
    return body;
}

bool downloadDefault(const QUrl& url, const QByteArray& userAgent, const QString& file,
                     const std::function<bool(qint64, qint64)>& progress, QString* error)
{
    bool partial = false;
    const auto attempt = [&](bool reload) {
        QSaveFile out(file);
        if (out.open(QIODevice::WriteOnly)) {
            if (!httpGet(url, userAgent, &out, nullptr, progress, kAssetStallTimeoutMs, error, &partial, reload))
                return false;
            if (out.commit()) {
                if (error)
                    error->clear();
                return true;
            }
        }
        if (error)
            *error = QStringLiteral("cannot write %1").arg(QDir::toNativeSeparators(file));
        return false;
    };
    return attempt(false) || (partial && attempt(true));
}

QString join(const QString& a, const QString& b) { return QDir::cleanPath(a + QLatin1Char('/') + b); }

bool removeTree(const QString& dir)
{
    QDir d(dir);
    return !d.exists() || d.removeRecursively();
}

// Unpacks a zip into dir. Windows 10 and later ship bsdtar as tar.exe, which reads zip; unzip and
// PowerShell's Expand-Archive are the fallbacks (a plain GNU tar cannot read zip, so on Linux this
// uses unzip).
bool extract(const QString& zip, const QString& dir, QString* error)
{
    if (!QDir().mkpath(dir)) {
        if (error)
            *error = QStringLiteral("cannot make %1").arg(QDir::toNativeSeparators(dir));
        return false;
    }
    const QList<QStringList> attempts = {
        {QStringLiteral("tar"), QStringLiteral("-xf"), zip, QStringLiteral("-C"), dir},
        {QStringLiteral("unzip"), QStringLiteral("-o"), QStringLiteral("-q"), zip, QStringLiteral("-d"), dir},
        {QStringLiteral("powershell"), QStringLiteral("-NoProfile"), QStringLiteral("-NonInteractive"), QStringLiteral("-Command"),
         QStringLiteral("Expand-Archive -LiteralPath '%1' -DestinationPath '%2' -Force").arg(zip, dir)},
    };
    QStringList reasons;
    for (const QStringList& args : attempts) {
        QProcess p;
        p.setProcessChannelMode(QProcess::MergedChannels);
        // Nothing here reads input: a tool that inherits the launcher's stdin can wait for a
        // close that never comes, which is what a test runner's stdin looks like.
        p.setStandardInputFile(QProcess::nullDevice());
        QElapsedTimer took;
        took.start();
        p.start(args.value(0), args.mid(1));
        if (!p.waitForStarted(5000)) {
            reasons << QStringLiteral("%1 did not start").arg(args.value(0));
            qWarning("update: %s did not start after %lld ms", qPrintable(args.value(0)), took.elapsed());
            continue;
        }
        // A tool that stops answering is not allowed to hold the update open: 30 s is many times
        // what any of these needs for a launcher zip, and the next attempt gets its own turn.
        if (!p.waitForFinished(30000) || p.exitStatus() != QProcess::NormalExit || p.exitCode() != 0) {
            reasons << QStringLiteral("%1: %2").arg(args.value(0), QString::fromLocal8Bit(p.readAll()).trimmed().section(QLatin1Char('\n'), 0, 0));
            qWarning("update: %s failed after %lld ms (exit %d): %s", qPrintable(args.value(0)), took.elapsed(), p.exitCode(),
                     qPrintable(reasons.last()));
            continue;
        }
        return true;
    }
    if (error)
        *error = QStringLiteral("cannot unpack %1 (%2)").arg(QFileInfo(zip).fileName(), reasons.join(QStringLiteral("; ")));
    return false;
}

// The directory that holds the launcher program inside an unpacked launcher zip.
QString findLauncherDir(const QString& root, const QString& program)
{
    if (QFileInfo::exists(join(root, program)))
        return root;
    QDirIterator it(root, {program}, QDir::Files, QDirIterator::Subdirectories);
    if (it.hasNext())
        return QFileInfo(it.next()).absolutePath();
    return {};
}

QByteArray userAgentFor(const QString& launcherVersion)
{
    return QStringLiteral("XSEmuLauncher/%1").arg(launcherVersion).toUtf8();
}

}

UpdateService::UpdateService(AppSettings& settings, ProcessGate& gate, QObject* parent)
    : QObject(parent)
    , m_settings(settings)
    , m_gate(gate)
{
    setAppDir(Paths::appDir());
    m_fetch = [version = launcherVersion()](const QUrl& url, QString* error, int timeoutMs) {
        return fetchDefault(url, userAgentFor(version), timeoutMs, error);
    };
    m_download = [version = launcherVersion()](const QUrl& url, const QString& file,
                                               const std::function<bool(qint64, qint64)>& progress, QString* error) {
        return downloadDefault(url, userAgentFor(version), file, progress, error);
    };
    refresh();
}

UpdateService::~UpdateService()
{
    m_cancel.store(true);
    if (m_thread) {
        m_thread->wait(10000);
        m_thread = nullptr;
    }
}

void UpdateService::setAppDir(const QString& appDir)
{
    m_appDir = QDir::cleanPath(appDir);
}

void UpdateService::setTransport(Fetch fetch, Download download)
{
    if (fetch)
        m_fetch = std::move(fetch);
    if (download)
        m_download = std::move(download);
}

QString UpdateService::launcherVersion() const { return QStringLiteral(XSEMU_VERSION); }

QString UpdateService::builtFromSourceNote() const
{
    return QStringLiteral("This launcher was built from source (version %1), so its own releases do not replace it.")
        .arg(launcherVersion());
}

void UpdateService::simulateForScreenshot(const Status& status)
{
    m_simulated = true;
    m_status = status;
    // the fixtures show what this build would really do: one built from source never offers itself
    if (!releasedBuild()) {
        m_status.launcherUpdate = false;
        m_status.state = State::UpToDate;
        m_status.message = builtFromSourceNote();
    }
    emit changed();
}

void UpdateService::refresh()
{
    if (m_status.busy() || m_simulated)
        return;
    m_status.launcherVersion = launcherVersion();
    if (!m_status.checkedAt.isValid())
        m_status.checkedAt = m_settings.lastUpdateCheck();
}

bool UpdateService::canInstall(QString* why) const
{
    const auto no = [why](const QString& reason) {
        if (why)
            *why = reason;
        return false;
    };
    if (why)
        why->clear();
    if (m_status.busy())
        return no(QStringLiteral("An update is already running."));
    if (!m_gate.isFree())
        return no(QStringLiteral("XSEmu is busy with %1. Stop it before updating.").arg(m_gate.ownerTitle().isEmpty() ? QStringLiteral("a game") : m_gate.ownerTitle()));
    if (const ProcessGate::External other = m_gate.external(); other.busy())
        return no(other.reason());
    if (!m_status.launcherUpdate)
        return no(QStringLiteral("XSEmu Launcher is up to date."));
#ifndef Q_OS_WIN
    if (!m_startUpdater)
        return no(QStringLiteral("The launcher replaces itself on Windows only. On this system, build it from source."));
#endif
    if (!QFileInfo(m_appDir).isWritable())
        return no(QStringLiteral("The launcher's folder is read-only, so it cannot replace itself."));
    return true;
}

void UpdateService::setState(State state, const QString& message)
{
    m_status.state = state;
    m_status.message = message;
    if (state != State::Idle && state != State::Failed)
        m_status.error.clear();
    emit changed();
}

void UpdateService::finishFailed(const QString& error)
{
    releaseGate();
    m_status.state = State::Failed;
    m_status.error = error;
    m_status.message = error;
    m_status.done = -1;
    m_status.total = -1;
    emit changed();
}

void UpdateService::post(std::function<void()> f)
{
    QMetaObject::invokeMethod(this, std::move(f), Qt::QueuedConnection);
}

void UpdateService::startWorker(std::function<void()> job)
{
    if (m_thread) {
        m_thread->wait();
        m_thread = nullptr;
    }
    m_cancel.store(false);
    QThread* t = QThread::create(std::move(job));
    m_thread = t;
    connect(t, &QThread::finished, t, &QObject::deleteLater);
    connect(t, &QThread::finished, this, [this, t] {
        if (m_thread == t)
            m_thread = nullptr;
    });
    t->start();
}

void UpdateService::cancel()
{
    if (!m_status.busy())
        return;
    m_cancel.store(true);
    m_status.message = QStringLiteral("Stopping...");
    emit changed();
}

void UpdateService::check(bool manual)
{
    if (m_status.busy())
        return;
    refresh();
    m_manual = manual;
    setState(State::Checking, QStringLiteral("Checking for updates..."));

    // Everything the worker needs, read here: QSettings is not shared with another thread.
    auto inputs = std::make_shared<CheckInputs>(CheckInputs{launcherVersion(), m_settings.prereleaseUpdates()});
    startWorker([this, inputs] { runCheck(*inputs); });
}

void UpdateService::runCheck(const CheckInputs& in)
{
    const auto fail = [this](const QString& why) {
        post([this, why] { finishFailed(why); });
    };
    QString error;
    const QByteArray list = m_fetch(QUrl(QString::fromLatin1(kApiReleases)), &error, 30000);
    if (m_cancel.load()) {
        post([this] { setState(State::Idle, QStringLiteral("Stopped checking.")); });
        return;
    }
    if (!error.isEmpty()) {
        fail(QStringLiteral("Could not read the release list: %1").arg(error));
        return;
    }
    QJsonParseError parseError;
    const QJsonDocument doc = QJsonDocument::fromJson(list, &parseError);
    if (parseError.error != QJsonParseError::NoError || !doc.isArray()) {
        fail(QStringLiteral("The release list is not what GitHub sends (%1).").arg(parseError.errorString()));
        return;
    }
    QList<QJsonObject> candidates;
    for (const QJsonValue& v : doc.array()) {
        const QJsonObject release = v.toObject();
        if (release.value(QLatin1String("draft")).toBool())
            continue;
        if (release.value(QLatin1String("prerelease")).toBool() && !in.prereleases)
            continue;
        if (releaseAssetUrl(release, QString::fromLatin1(kManifestAsset)).isEmpty())
            continue;
        QString tag = release.value(QLatin1String("tag_name")).toString().trimmed();
        if (tag.startsWith(QLatin1Char('v')))
            tag = tag.mid(1);
        if (!newerThan(tag, in.launcher))
            continue;
        candidates.append(release);
    }
    std::sort(candidates.begin(), candidates.end(), [](const QJsonObject& a, const QJsonObject& b) {
        return compare(ReleaseVersion::parse(a.value(QLatin1String("tag_name")).toString()),
                       ReleaseVersion::parse(b.value(QLatin1String("tag_name")).toString())) > 0;
    });

    Status found;
    QString why;
    int asked = 0;
    bool unreadable = false;
    for (const QJsonObject& release : candidates) {
        if (asked++ >= 5 || m_cancel.load())
            break;
        const QString url = releaseAssetUrl(release, QString::fromLatin1(kManifestAsset));
        QString fetchError;
        const QByteArray bytes = m_fetch(QUrl(url), &fetchError, 30000);
        if (!fetchError.isEmpty()) {
            unreadable = true;
            continue;
        }
        QString parseWhy;
        const QJsonObject manifest = parseJsonObject(bytes, &parseWhy);
        if (!parseWhy.isEmpty())
            continue;
        QString releaseWhy;
        const ReleaseInfo info = parseRelease(release, manifest, &releaseWhy);
        if (!info.hasParts()) {
            why = releaseWhy;
            unreadable = true;
            continue;
        }
        Status s;
        s.release = info;
        s.launcherVersion = in.launcher;
        s.launcherUpdate = releasedBuild() && info.launcher.valid() && newerThan(info.launcher.version, in.launcher);
        s.checkedAt = QDateTime::currentDateTimeUtc();
        if (s.updateAvailable()) {
            found = s;
            break;
        }
    }

    post([this, found, asked, unreadable] {
        const bool had = found.updateAvailable();
        m_status.release = found.release;
        m_status.launcherUpdate = found.launcherUpdate;
        m_status.checkedAt = QDateTime::currentDateTimeUtc();
        m_settings.setLastUpdateCheck(m_status.checkedAt);
        m_status.done = -1;
        m_status.total = -1;
        m_status.state = had ? State::Available : State::UpToDate;
        if (had) {
            m_status.message = QStringLiteral("XSEmu Launcher %1 is available.").arg(found.release.launcher.version);
        } else {
            m_status.message = asked == 0
                ? QStringLiteral("No newer release than %1 was found.").arg(launcherVersion())
                : QStringLiteral("XSEmu Launcher %1 is up to date.").arg(launcherVersion());
            if (!releasedBuild())
                m_status.message = builtFromSourceNote();
            if (unreadable)
                m_status.message += QStringLiteral(" Some newer releases could not be read, so one may still be there.");
        }
        emit changed();
    });
}

void UpdateService::releaseGate()
{
    if (m_gate.owner() == ProcessGate::Owner::Update)
        m_gate.release(ProcessGate::Owner::Update);
}

void UpdateService::install()
{
    QString why;
    if (!canInstall(&why)) {
        finishFailed(why);
        return;
    }
    // Hold the one-process gate for the whole update. A game or a warm-up started mid-download would
    // otherwise be replaced under, or killed by the launcher quitting to update itself.
    if (!m_gate.acquire(ProcessGate::Owner::Update, QStringLiteral("the launcher update"), [this] { cancel(); })) {
        finishFailed(QStringLiteral("Something else is running the emulator. An update needs the launcher idle."));
        return;
    }
    const ReleasePart releasePart = m_status.release.launcher;
    m_status.state = State::Downloading;
    m_status.message = QStringLiteral("Downloading %1...").arg(releasePart.asset);
    m_status.error.clear();
    m_status.done = 0;
    m_status.total = releasePart.size;
    emit changed();
    startWorker([this, releasePart] { runInstall(releasePart); });
}

void UpdateService::runInstall(const ReleasePart& releasePart)
{
    const auto fail = [this](const QString& why) {
        post([this, why] { finishFailed(why); });
    };
    const QString updateDir = join(m_appDir, QString::fromLatin1(kUpdateDir));
    removeTree(updateDir);
    if (!QDir().mkpath(updateDir)) {
        fail(QStringLiteral("Could not write to %1.").arg(QDir::toNativeSeparators(m_appDir)));
        return;
    }
    const QString asset = join(updateDir, releasePart.asset);
    QString error;
    qint64 lastShown = -1;
    const bool downloaded = m_download(
        QUrl(releasePart.url), asset,
        [this, &lastShown](qint64 done, qint64 total) {
            const qint64 step = lastShown < 0 ? 0 : (total > 0 ? qMax<qint64>(1, total / 100) : 1 << 20);
            if (lastShown < 0 || done - lastShown >= step) {
                lastShown = done;
                post([this, done, total] {
                    m_status.done = done;
                    m_status.total = total;
                    emit changed();
                });
            }
            return !m_cancel.load();
        },
        &error);
    if (!downloaded) {
        fail(error == QLatin1String("cancelled") ? QStringLiteral("Stopped.") : QStringLiteral("Could not download %1: %2").arg(releasePart.asset, error));
        return;
    }
    post([this] { setState(State::Applying, QStringLiteral("Checking the download...")); });
    if (m_gate.owner() != ProcessGate::Owner::Update) {
        fail(QStringLiteral("The update lost its turn to a game or a warm-up; nothing was replaced."));
        return;
    }
    if (const ProcessGate::External other = m_gate.external(); other.busy()) {
        fail(QStringLiteral("An XSEmu process is running outside the launcher (%1); nothing was replaced.").arg(other.reason()));
        return;
    }
    const QFileInfo file(asset);
    if (!file.isFile()) {
        fail(QStringLiteral("Could not read the downloaded %1.").arg(releasePart.asset));
        return;
    }
    if (releasePart.size >= 0 && file.size() != releasePart.size) {
        fail(QStringLiteral("Downloaded %1 bytes for %2; expected %3.")
                 .arg(file.size()).arg(releasePart.asset).arg(releasePart.size));
        return;
    }
    const QString digest = fileSha256(asset);
    if (digest.isEmpty()) {
        fail(QStringLiteral("Could not read the downloaded %1.").arg(releasePart.asset));
        return;
    }
    if (digest.compare(releasePart.sha256, Qt::CaseInsensitive) != 0) {
        fail(QStringLiteral("%1 does not have the SHA-256 its release says.").arg(releasePart.asset));
        return;
    }
    const QString unpacked = join(updateDir, QStringLiteral("launcher"));
    post([this, name = releasePart.asset] {
        m_status.message = QStringLiteral("Unpacking %1...").arg(name);
        emit changed();
    });
    if (!extract(asset, unpacked, &error)) {
        fail(error);
        return;
    }
    const QString program = QStringLiteral("XSEmuLauncher.exe");
    const QString stage = findLauncherDir(unpacked, program);
    if (stage.isEmpty()) {
        fail(QStringLiteral("The launcher's zip has no %1.").arg(program));
        return;
    }
    const QString backup = join(updateDir, QStringLiteral("backup"));
    const QString log = join(QDir::tempPath(), QStringLiteral("xsemu-launcher-update.log"));
    const QString script = writeUpdaterScript(&error);
    if (script.isEmpty()) {
        fail(error);
        return;
    }
    const QStringList args = {QStringLiteral("-NoProfile"), QStringLiteral("-ExecutionPolicy"), QStringLiteral("Bypass"),
                              QStringLiteral("-WindowStyle"), QStringLiteral("Hidden"), QStringLiteral("-File"), script,
                              QStringLiteral("-WaitPid"), QString::number(QCoreApplication::applicationPid()),
                              QStringLiteral("-AppDir"), m_appDir, QStringLiteral("-Stage"), stage,
                              QStringLiteral("-Backup"), backup, QStringLiteral("-Log"), log,
                              QStringLiteral("-Program"), program};
    const bool started = m_startUpdater ? m_startUpdater(args) : QProcess::startDetached(QStringLiteral("powershell.exe"), args);
    if (!started) {
        fail(QStringLiteral("Could not start the updater."));
        return;
    }
    post([this] {
        releaseGate();
        m_status.state = State::Applying;
        m_status.message = QStringLiteral("Restarting the launcher to finish the update...");
        m_status.done = -1;
        m_status.total = -1;
        emit changed();
        emit launcherUpdateReady();
    });
}

QString UpdateService::writeUpdaterScript(QString* error) const
{
    // Runs after the launcher has exited (it cannot replace the program or the Qt libraries that are
    // loaded), keeps a copy of every file it replaces, starts the new launcher, and only then removes
    // the backup. A failure restores the backup and starts the old launcher again.
    const QString script = join(QDir::tempPath(), QStringLiteral("xsemu-launcher-update.ps1"));
    QSaveFile out(script);
    if (!out.open(QIODevice::WriteOnly | QIODevice::Truncate)) {
        if (error)
            *error = QStringLiteral("Could not write the updater script to %1.").arg(QDir::toNativeSeparators(script));
        return {};
    }
    const QString text = QStringLiteral(R"([CmdletBinding()]
param([int]$WaitPid, [string]$AppDir, [string]$Stage, [string]$Backup, [string]$Log, [string]$Program)
$ErrorActionPreference = 'Stop'
function Note([string]$What) { "$(Get-Date -Format o) $What" | Add-Content -LiteralPath $Log }
function Restore-Backup {
  if (-not (Test-Path -LiteralPath $Backup)) { return }
  $root = (Resolve-Path -LiteralPath $Backup).Path
  foreach ($f in Get-ChildItem -LiteralPath $root -Recurse -File) {
    $dest = Join-Path $AppDir $f.FullName.Substring($root.Length).TrimStart('\')
    Copy-Item -LiteralPath $f.FullName -Destination $dest -Force
  }
  Note 'the previous launcher files are back'
}
try {
  Note "waiting for the launcher ($WaitPid) to exit"
  $deadline = (Get-Date).AddMinutes(3)
  while ((Get-Process -Id $WaitPid -ErrorAction SilentlyContinue) -and ((Get-Date) -lt $deadline)) { Start-Sleep -Milliseconds 250 }
  if (Get-Process -Id $WaitPid -ErrorAction SilentlyContinue) { throw 'the launcher did not exit' }
  New-Item -ItemType Directory -Force -Path $Backup | Out-Null
  $addedFile = "$Backup.added.txt"
  Remove-Item -LiteralPath $addedFile -Force -ErrorAction SilentlyContinue
  $root = (Resolve-Path -LiteralPath $Stage).Path
  $files = @(Get-ChildItem -LiteralPath $root -Recurse -File)
  Note "replacing $($files.Count) files from $root"
  foreach ($f in $files) {
    # Either separator: the relative path is what decides whether a file is under core\, and the
    # regex below keeps a launcher update from touching that folder (an older install keeps its own
    # files there).
    $rel = $f.FullName.Substring($root.Length).TrimStart('\', '/')
    if ($rel -match '^core[\\/]') { Note "keeping $rel : a launcher update leaves the core folder alone"; continue }
    $dest = Join-Path $AppDir $rel
    if (Test-Path -LiteralPath $dest) {
      $bak = Join-Path $Backup $rel
      New-Item -ItemType Directory -Force -Path (Split-Path -LiteralPath $bak) | Out-Null
      Copy-Item -LiteralPath $dest -Destination $bak -Force
    } else {
      Add-Content -LiteralPath $addedFile -Value $rel
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -LiteralPath $dest) | Out-Null
    Copy-Item -LiteralPath $f.FullName -Destination $dest -Force
  }
  Note 'files replaced; starting the new launcher'
  $new = Start-Process -FilePath (Join-Path $AppDir $Program) -PassThru
  Start-Sleep -Seconds 8
  if ($null -eq $new -or $new.HasExited) { throw 'the new launcher exited at once' }
  Note "the new launcher ($($new.Id)) is up; removing the backup"
  Remove-Item -LiteralPath $Backup -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath $addedFile -Force -ErrorAction SilentlyContinue
  Remove-Item -LiteralPath $Stage -Recurse -Force -ErrorAction SilentlyContinue
  Note 'done'
} catch {
  Note "failed: $($_.Exception.Message); restoring"
  if (Test-Path -LiteralPath $addedFile) {
    # files the update brought that the old launcher does not know: a rollback takes them away again
    foreach ($rel in Get-Content -LiteralPath $addedFile) { Remove-Item -LiteralPath (Join-Path $AppDir $rel) -Force -ErrorAction SilentlyContinue }
    Remove-Item -LiteralPath $addedFile -Force -ErrorAction SilentlyContinue
  }
  Restore-Backup
  Start-Process -FilePath (Join-Path $AppDir $Program)
}
)");
    const bool wrote = out.write(text.toUtf8()) > 0 && out.commit();
    if (!wrote) {
        if (error)
            *error = QStringLiteral("Could not write the updater script to %1.").arg(QDir::toNativeSeparators(script));
        return {};
    }
    return script;
}

void UpdateService::noteTestLever(const QString& line)
{
    // Beside the settings file, so a test with a data folder of its own keeps the record with it.
    QFile log(QFileInfo(m_settings.fileName()).absolutePath() + QStringLiteral("/update-test.log"));
    if (log.open(QIODevice::WriteOnly | QIODevice::Append | QIODevice::Text))
        log.write(QDateTime::currentDateTime().toString(Qt::ISODate).toUtf8() + ' ' + line.toUtf8() + '\n');
    qWarning("XSEMU_UPDATE_TEST: %s", qUtf8Printable(line));
}

void UpdateService::armTestLever(const QString& lever)
{
    if (lever.isEmpty())
        return;
    if (lever != QLatin1String("install")) {
        noteTestLever(QStringLiteral("'%1' is not install; nothing is armed").arg(lever));
        return;
    }
    m_testLever = lever;
    noteTestLever(QStringLiteral("armed '%1'").arg(lever));
    connect(this, &UpdateService::changed, this, &UpdateService::stepTestInstall);
}

void UpdateService::stepTestInstall()
{
    if (m_testLever != QLatin1String("install"))
        return;
    // One failure ends the run for good, whatever a later check finds.
    if (m_status.state == State::Failed) {
        m_testLever.clear();
        noteTestLever(QStringLiteral("stopped after a failed step"));
        return;
    }
    // Only the settled "something is available" state moves the sequence on.
    if (m_status.state != State::Available)
        return;
    if (m_status.launcherUpdate && !m_testInstalledLauncher) {
        m_testInstalledLauncher = true;
        noteTestLever(QStringLiteral("install: the launcher, %1 to %2").arg(launcherVersion(), m_status.release.launcher.version));
        install();
    }
}
