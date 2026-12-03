#include "FakeRun.h"

#include "Scene.h"

#include <QCoreApplication>
#include <QDir>
#include <QFile>
#include <QGuiApplication>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QRandomGenerator>
#include <QWindow>

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <optional>

#ifdef FAKE_XSEMU_XCB
#include <xcb/xcb.h>
#endif

namespace {

qint64 freeRamMb()
{
    QFile f(QStringLiteral("/proc/meminfo"));
    if (!f.open(QIODevice::ReadOnly))
        return 9830;
    for (const QByteArray& line : f.readAll().split('\n')) {
        if (line.startsWith("MemAvailable:"))
            return line.mid(13).simplified().split(' ').value(0).toLongLong() / 1024;
    }
    return 9830;
}

QSize hostSize(quintptr host)
{
#ifdef FAKE_XSEMU_XCB
    static xcb_connection_t* conn = xcb_connect(nullptr, nullptr);
    if (!conn || xcb_connection_has_error(conn))
        return {};
    xcb_get_geometry_reply_t* g = xcb_get_geometry_reply(conn, xcb_get_geometry(conn, static_cast<xcb_drawable_t>(host)), nullptr);
    if (!g)
        return {};
    const QSize s(g->width, g->height);
    free(g);
    return s;
#else
    Q_UNUSED(host);
    return {};
#endif
}

bool hasManifest(const QString& folder)
{
    const QDir d(folder);
    for (const QString& f : d.entryList(QDir::Files)) {
        if (f.compare(QLatin1String("MicrosoftGame.config"), Qt::CaseInsensitive) == 0)
            return true;
    }
    return false;
}

// The settings the fake Core declares in the "settings" scenario (protocol v2).
const QJsonArray& settingsSchema()
{
    static const QJsonArray schema = QJsonDocument::fromJson(R"j([
        {"id":"present.vsync","group":"Present","label":"Vsync","help":"Wait for the display's refresh.","apply":"live","default":true,"type":"bool"},
        {"id":"present.frame_cap","group":"Present","label":"Frame cap","help":"0: no cap.","apply":"live","default":0,"type":"int","min":0,"max":360,"unit":"fps"},
        {"id":"overlay.corner","group":"Overlay","label":"Corner","help":"Where the overlay sits.","apply":"live","default":"left","type":"choice","options":["left","right"]},
        {"id":"console.profile","group":"System","label":"Console","help":"The console the title is told it runs on.","apply":"restart","default":"series_s","type":"choice","options":["series_s","series_x"]}
    ])j").array();
    return schema;
}

std::optional<QJsonObject> settingDef(const QString& id)
{
    for (const QJsonValue& d : settingsSchema()) {
        if (d.toObject().value(QStringLiteral("id")).toString() == id)
            return d.toObject();
    }
    return std::nullopt;
}

// What core/crates/settings applies: a number clamped into range, a choice by its option's name.
std::optional<QJsonValue> acceptSetting(const QJsonObject& def, const QJsonValue& v)
{
    const QString type = def.value(QStringLiteral("type")).toString();
    const double min = def.value(QStringLiteral("min")).toDouble();
    const double max = def.value(QStringLiteral("max")).toDouble();
    if (type == QLatin1String("bool") && v.isBool())
        return v;
    if (type == QLatin1String("int") && v.isDouble())
        return QJsonValue(static_cast<qint64>(std::clamp(std::round(v.toDouble()), min, max)));
    if (type == QLatin1String("float") && v.isDouble())
        return QJsonValue(std::clamp(v.toDouble(), min, max));
    if (type == QLatin1String("choice") && v.isString() && def.value(QStringLiteral("options")).toArray().contains(v))
        return v;
    return std::nullopt;
}

// The subset of TOML a launcher's settings file uses: "group.name" = value, or [group] then name = value.
QList<QPair<QString, QJsonValue>> readSettingsFile(const QString& path)
{
    QFile f(path);
    if (!f.open(QIODevice::ReadOnly))
        return {};
    QList<QPair<QString, QJsonValue>> out;
    QString group;
    for (QString line : QString::fromUtf8(f.readAll()).split(QLatin1Char('\n'))) {
        line = line.trimmed();
        if (line.isEmpty() || line.startsWith(QLatin1Char('#')))
            continue;
        if (line.startsWith(QLatin1Char('['))) {
            group = line.mid(1, line.indexOf(QLatin1Char(']')) - 1).trimmed();
            continue;
        }
        const qsizetype eq = line.indexOf(QLatin1Char('='));
        if (eq < 0)
            continue;
        QString key = line.left(eq).trimmed();
        if (key.startsWith(QLatin1Char('"')) && key.endsWith(QLatin1Char('"')))
            key = key.mid(1, key.size() - 2);
        const QJsonDocument value = QJsonDocument::fromJson("[" + line.mid(eq + 1).trimmed().toUtf8() + "]");
        if (value.isArray() && value.array().size() == 1)
            out << qMakePair(group.isEmpty() ? key : group + QLatin1Char('.') + key, value.array().first());
    }
    return out;
}

}

FakeRun::FakeRun(Options o, QObject* parent)
    : QObject(parent)
    , m_o(std::move(o))
{
    m_stats.setInterval(1000);
    connect(&m_stats, &QTimer::timeout, this, &FakeRun::sendStats);
    connect(&m_socket, &QLocalSocket::readyRead, this, [this] {
        m_buffer += m_socket.readAll();
        qsizetype nl;
        while ((nl = m_buffer.indexOf('\n')) >= 0) {
            onCommand(m_buffer.left(nl));
            m_buffer.remove(0, nl + 1);
        }
    });
    connect(&m_socket, &QLocalSocket::disconnected, this, [] {
        // the launcher went away: end like a title whose host closed
        std::fprintf(stderr, "fake-xsemu: control pipe closed, exiting\n");
        QCoreApplication::exit(0);
    });
}

void FakeRun::send(const QJsonObject& o)
{
    if (m_socket.state() != QLocalSocket::ConnectedState)
        return;
    m_socket.write(QJsonDocument(o).toJson(QJsonDocument::Compact) + '\n');
    m_socket.flush();
}

void FakeRun::sendState(const char* state)
{
    m_state = QLatin1String(state);
    send({{QStringLiteral("ev"), QStringLiteral("state")}, {QStringLiteral("state"), m_state}});
}

void FakeRun::start()
{
    m_clock.start();
    m_scene = new Scene;
    if (m_o.hostHwnd != 0) {
        m_host = QWindow::fromWinId(static_cast<WId>(m_o.hostHwnd));
        m_scene->setParent(m_host);
        m_scene->setFlags(Qt::FramelessWindowHint);
        followHost();
        m_follow.setInterval(100);
        connect(&m_follow, &QTimer::timeout, this, &FakeRun::followHost);
        m_follow.start();
        m_scene->show();
    } else {
        m_scene->setTitle(QStringLiteral("fake-xsemu – %1").arg(QDir(m_o.folder).dirName()));
        m_scene->resize(1280, 720);
        m_scene->show();
    }
    m_scene->setForwardKeys(m_o.hostHwnd != 0); // keys go to the launcher only when hosted
    connect(m_scene, &Scene::launcherKey, this, [this](const QString& key) {
        send({{QStringLiteral("ev"), QStringLiteral("key")}, {QStringLiteral("key"), key}});
    });

    if (!m_o.pipe.isEmpty()) {
        m_socket.connectToServer(m_o.pipe);
        if (!m_socket.waitForConnected(3000))
            std::fprintf(stderr, "fake-xsemu: could not connect to control pipe %s\n", qPrintable(m_o.pipe));
    }
    if (speaksSettings()) {
        for (const QJsonValue& d : settingsSchema())
            m_settingValues.insert(d.toObject().value(QStringLiteral("id")).toString(), d.toObject().value(QStringLiteral("default")));
        for (const auto& [id, value] : readSettingsFile(m_o.settingsFile)) {
            const std::optional<QJsonObject> def = settingDef(id);
            if (const std::optional<QJsonValue> v = def ? acceptSetting(*def, value) : std::nullopt)
                m_settingValues.insert(id, *v);
        }
    }
    QJsonObject hello{{QStringLiteral("ev"), QStringLiteral("hello")},
                      {QStringLiteral("proto"), speaksSettings() ? 2 : 1},
                      {QStringLiteral("pid"), QCoreApplication::applicationPid()},
                      {QStringLiteral("version"), QStringLiteral("0.0.0-fake")}};
    if (m_o.scenario == QLatin1String("files_missing") || !hasManifest(m_o.folder)) {
        // a boot failure in the outer "XSEmu run": hello without a title, then exit reason error
        send(hello);
        QTimer::singleShot(400, this, [this] {
            exitWith("error", 2, QStringLiteral("game files missing: %1 has no MicrosoftGame.config or its executable")
                                     .arg(QDir::toNativeSeparators(m_o.folder)));
        });
        return;
    }
    hello.insert(QStringLiteral("title"), QDir(m_o.folder).dirName());
    // like the Core, the hello names the console its console.profile chose when it started
    const bool seriesX = m_settingValues.value(QStringLiteral("console.profile")) == QJsonValue(QStringLiteral("series_x"));
    hello.insert(QStringLiteral("device_type"), seriesX ? QStringLiteral("anaconda") : QStringLiteral("lockhart"));
    if (m_o.hostHwnd != 0)
        hello.insert(QStringLiteral("hwnd"), QString::number(static_cast<qulonglong>(m_scene->winId()), 16));
    send(hello);
    sendState("booting");
    if (speaksSettings())
        sendSettings();
    m_stats.start();
    const int bootMs = m_o.scenario == QLatin1String("slow_boot") ? 8000 : 1500;
    QTimer::singleShot(bootMs, this, &FakeRun::enterRunning);
}

void FakeRun::enterRunning()
{
    if (m_state == QLatin1String("paused")) {
        // boot finishes while paused: the first frame waits for resume
        m_scene->setBooting(false);
        return;
    }
    if (m_state != QLatin1String("booting"))
        return;
    m_scene->setBooting(false);
    sendState("running");
    if (speaksSettings()) {
        // the player turns vsync off in the F3 overlay
        setSetting(QStringLiteral("present.vsync"), false, "overlay");
    } else if (m_o.scenario == QLatin1String("crash")) {
        QTimer::singleShot(3000, this, [this] {
            send({{QStringLiteral("ev"), QStringLiteral("exit")}, {QStringLiteral("code"), -1073741819},
                  {QStringLiteral("reason"), QStringLiteral("crash")},
                  {QStringLiteral("message"), QStringLiteral("EXCEPTION_ACCESS_VIOLATION reading 0x0000000000000010 in fake_title.exe+0x1a2b30")}});
            std::fflush(nullptr);
            std::_Exit(static_cast<int>(0xC0000005u));
        });
    } else if (m_o.scenario == QLatin1String("device_removed")) {
        QTimer::singleShot(3000, this, [this] {
            exitWith("device_removed", static_cast<int>(0x887A0006u), QStringLiteral("DXGI_ERROR_DEVICE_HUNG (0x887A0006): the GPU stopped responding"));
        });
    }
}

void FakeRun::sendStats()
{
    // once a second while booting or running; nothing while paused
    if (m_state != QLatin1String("booting") && m_state != QLatin1String("running"))
        return;
    QJsonObject o{{QStringLiteral("ev"), QStringLiteral("stats")}, {QStringLiteral("ram_free_mb"), freeRamMb()}};
    const Scene::Window w = m_scene ? m_scene->takeWindow() : Scene::Window{};
    if (m_state == QLatin1String("running")) {
        m_pipelines += QRandomGenerator::global()->bounded(40);
        o.insert(QStringLiteral("fps"), w.frames);
        o.insert(QStringLiteral("frame_ms"), qRound(w.meanMs * 10) / 10.0);
        o.insert(QStringLiteral("worst_ms"), qRound(w.worstMs * 10) / 10.0);
        o.insert(QStringLiteral("stalls"), w.stalls);
        o.insert(QStringLiteral("pipelines"), m_pipelines);
        o.insert(QStringLiteral("compiling"), QRandomGenerator::global()->bounded(3));
    }
    // a fake has no adapter to query: vram_used_mb / vram_budget_mb are left out, as the protocol asks
    send(o);
}

void FakeRun::onCommand(const QByteArray& line)
{
    const QJsonObject o = QJsonDocument::fromJson(line).object();
    const QString cmd = o.value(QStringLiteral("cmd")).toString();
    if (cmd == QLatin1String("pause") && (m_state == QLatin1String("running") || m_state == QLatin1String("booting"))) {
        m_scene->setPaused(true);
        sendState("paused");
    } else if (cmd == QLatin1String("resume") && m_state == QLatin1String("paused")) {
        m_scene->setPaused(false);
        sendState(m_scene->framePresentedYet() ? "running" : "booting");
    } else if (cmd == QLatin1String("stop")) {
        sendState("stopping");
        QTimer::singleShot(300, this, [this] { exitWith("stopped", 0, QString()); });
    } else if (cmd == QLatin1String("overlay")) {
        const QJsonValue on = o.value(QStringLiteral("on"));
        m_overlay = on.isBool() ? on.toBool() : !m_overlay;
        m_scene->setOverlay(m_overlay);
    } else if (cmd == QLatin1String("focus")) {
        m_scene->requestActivate();
    } else if (cmd == QLatin1String("settings") && speaksSettings()) {
        sendSettings();
    } else if (cmd == QLatin1String("set") && speaksSettings()) {
        setSetting(o.value(QStringLiteral("id")).toString(), o.value(QStringLiteral("value")), "launcher");
    }
}

bool FakeRun::speaksSettings() const
{
    return m_o.scenario == QLatin1String("settings");
}

void FakeRun::sendSettings()
{
    send({{QStringLiteral("ev"), QStringLiteral("settings")}, {QStringLiteral("schema"), settingsSchema()}, {QStringLiteral("values"), m_settingValues}});
}

void FakeRun::setSetting(const QString& id, const QJsonValue& value, const char* source)
{
    const std::optional<QJsonObject> def = settingDef(id);
    const std::optional<QJsonValue> applied = def ? acceptSetting(*def, value) : std::nullopt;
    if (!applied) {
        send({{QStringLiteral("ev"), QStringLiteral("setting_error")}, {QStringLiteral("id"), id},
              {QStringLiteral("message"), def ? QStringLiteral("wrong value type for setting %1").arg(id) : QStringLiteral("no setting is called %1").arg(id)}});
        return;
    }
    // like the Core, only a change is echoed
    if (m_settingValues.value(id) == *applied)
        return;
    m_settingValues.insert(id, *applied);
    send({{QStringLiteral("ev"), QStringLiteral("setting")}, {QStringLiteral("id"), id}, {QStringLiteral("value"), *applied}, {QStringLiteral("source"), QLatin1String(source)}});
}

void FakeRun::exitWith(const char* reason, int code, const QString& message)
{
    send({{QStringLiteral("ev"), QStringLiteral("exit")}, {QStringLiteral("code"), code},
          {QStringLiteral("reason"), QLatin1String(reason)}, {QStringLiteral("message"), message}});
    m_socket.waitForBytesWritten(500);
    QCoreApplication::exit(code);
}

void FakeRun::followHost()
{
    if (!m_host || !m_scene)
        return;
    // Qt does not track a foreign window's size, so ask the window system, the way the real emulator
    // polls GetClientRect on the host.
    const QSize s = hostSize(m_o.hostHwnd);
    if (s.isValid() && m_scene->geometry() != QRect(QPoint(0, 0), s))
        m_scene->setGeometry(QRect(QPoint(0, 0), s));
}
