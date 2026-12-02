#include "Protocol.h"

#include <QFile>
#include <QRegularExpression>
#include <QTest>

using namespace Protocol;

#define QCOMPARE_ENUM(a, b) QCOMPARE(static_cast<int>(a), static_cast<int>(b))

class TestProtocol : public QObject {
    Q_OBJECT
private slots:
    void everyExampleInTheDocParses();
    void everyCommandIsInTheDoc();
    void hello();
    void stateAndStats();
    void statsLeavesOutWhatIsMissing();
    void exitReasons();
    void warmupLines();
    void invalidAndUnknown();
    void commands();
    void settings();
    void settingChangesAndErrors();
};

static QString protocolDoc()
{
    QFile f(QStringLiteral(XSEMU_PROTOCOL_DOC));
    return f.open(QIODevice::ReadOnly | QIODevice::Text) ? QString::fromUtf8(f.readAll()) : QString();
}

// inline `{"ev":...}` examples, and the lines of the json blocks
static QList<QByteArray> docExamples()
{
    const QString doc = protocolDoc();
    QList<QByteArray> out;
    static const QRegularExpression inlineRe(QStringLiteral("`(\\{\"ev\":[^`]*\\})`"));
    static const QRegularExpression blockRe(QStringLiteral("^(\\{\"ev\":.*\\})$"), QRegularExpression::MultilineOption);
    for (const QRegularExpression* re : {&inlineRe, &blockRe}) {
        auto it = re->globalMatch(doc);
        while (it.hasNext())
            out << it.next().captured(1).toUtf8();
    }
    return out;
}

void TestProtocol::everyExampleInTheDocParses()
{
    const QList<QByteArray> lines = docExamples();
    QVERIFY2(lines.size() >= 12, qPrintable(QStringLiteral("found %1 examples").arg(lines.size())));
    for (const QByteArray& l : lines) {
        const Event e = parse(l);
        QVERIFY2(!std::holds_alternative<Invalid>(e), l.constData());
        QVERIFY2(!std::holds_alternative<Unknown>(e), l.constData());
    }
}

void TestProtocol::everyCommandIsInTheDoc()
{
    const QString doc = protocolDoc();
    QVERIFY(!doc.isEmpty());
    for (const QByteArray& c : {Command::pause(), Command::resume(), Command::stop(), Command::focus(), Command::cancel(), Command::overlay(true),
                                Command::set(QStringLiteral("present.frame_cap"), 60), Command::settings()})
        QVERIFY2(doc.contains(QString::fromUtf8(c.trimmed())), c.constData());
}

void TestProtocol::hello()
{
    const Event e = parse(R"j({"ev":"hello","proto":1,"pid":4242,"version":"0.1.0","title":"Some.Title","device_type":"lockhart","hwnd":"1a2b3c"})j");
    const auto* h = std::get_if<Hello>(&e);
    QVERIFY(h);
    QCOMPARE(h->proto, 1);
    QCOMPARE(h->pid, 4242);
    QCOMPARE(h->version, QStringLiteral("0.1.0"));
    QCOMPARE(h->deviceType, QStringLiteral("lockhart"));
    QCOMPARE(h->hwnd, QStringLiteral("1a2b3c"));
    const Event noHwnd = parse(R"j({"ev":"hello","proto":1,"pid":1})j");
    QVERIFY(std::get<Hello>(noHwnd).hwnd.isEmpty());
    QCOMPARE(std::get<Hello>(parse(R"j({"ev":"hello","proto":2,"pid":1})j")).proto, 2);
}

void TestProtocol::stateAndStats()
{
    QCOMPARE_ENUM(std::get<State>(parse(R"j({"ev":"state","state":"booting"})j")).state, GameState::Booting);
    QCOMPARE_ENUM(std::get<State>(parse(R"j({"ev":"state","state":"running"})j")).state, GameState::Running);
    QCOMPARE_ENUM(std::get<State>(parse(R"j({"ev":"state","state":"paused"})j")).state, GameState::Paused);
    QCOMPARE_ENUM(std::get<State>(parse(R"j({"ev":"state","state":"stopping"})j")).state, GameState::Stopping);
    QCOMPARE_ENUM(std::get<State>(parse(R"j({"ev":"state","state":"dancing"})j")).state, GameState::Unknown);
    const Stats s = std::get<Stats>(parse(R"j({"ev":"stats","fps":58.2,"frame_ms":17.2,"ram_free_mb":9830,"vram_used_mb":5222,"vram_budget_mb":8192,"stalls":0,"worst_ms":34.0,"pipelines":41906,"compiling":0})j"));
    QCOMPARE(*s.fps, 58.2);
    QCOMPARE(*s.frameMs, 17.2);
    QCOMPARE(*s.ramFreeMb, 9830);
    QCOMPARE(*s.vramUsedMb, 5222);
    QCOMPARE(*s.vramBudgetMb, 8192);
    QCOMPARE(*s.stalls, 0);
    QCOMPARE(*s.pipelines, 41906);
}

void TestProtocol::statsLeavesOutWhatIsMissing()
{
    const Stats s = std::get<Stats>(parse(R"j({"ev":"stats","fps":30,"extra":"ignored"})j"));
    QVERIFY(s.fps.has_value());
    QVERIFY(!s.frameMs.has_value());
    QVERIFY(!s.vramUsedMb.has_value());
    QVERIFY(!s.ramFreeMb.has_value());
}

void TestProtocol::exitReasons()
{
    const Exit stopped = std::get<Exit>(parse(R"j({"ev":"exit","code":0,"reason":"stopped","message":""})j"));
    QCOMPARE_ENUM(stopped.reason, ExitReason::Stopped);
    QCOMPARE_ENUM(std::get<Exit>(parse(R"j({"ev":"exit","code":0,"reason":"title_exit"})j")).reason, ExitReason::TitleExit);
    const Exit crash = std::get<Exit>(parse(R"j({"ev":"exit","code":-1073741819,"reason":"crash","message":"access violation in game.exe+0x1234"})j"));
    QCOMPARE_ENUM(crash.reason, ExitReason::Crash);
    QCOMPARE(crash.code, -1073741819);
    QCOMPARE(crash.message, QStringLiteral("access violation in game.exe+0x1234"));
    QCOMPARE_ENUM(std::get<Exit>(parse(R"j({"ev":"exit","code":5,"reason":"device_removed","message":"DXGI_ERROR_DEVICE_HUNG"})j")).reason, ExitReason::DeviceRemoved);
    QCOMPARE_ENUM(std::get<Exit>(parse(R"j({"ev":"exit","code":2,"reason":"error","message":"game files missing"})j")).reason, ExitReason::Error);
    QCOMPARE_ENUM(std::get<Exit>(parse(R"j({"ev":"exit","code":2,"reason":"later"})j")).reason, ExitReason::Unknown);
}

void TestProtocol::warmupLines()
{
    const WarmupStart s = std::get<WarmupStart>(parse(R"j({"ev":"warmup_start","total":41906,"full":false,"threads":16})j"));
    QCOMPARE(s.total, 41906);
    QCOMPARE(s.threads, 16);
    const WarmupProgress p = std::get<WarmupProgress>(parse(R"j({"ev":"warmup_progress","done":27292,"total":41906,"keys_per_s":243.0,"eta_s":60,"ram_free_mb":12288,"giants_compiling":2,"in_flight":5,"failed":0,"phase":"bound","paused_for_ram":false})j"));
    QCOMPARE(p.done, 27292);
    QCOMPARE(p.total, 41906);
    QCOMPARE(p.keysPerS, 243.0);
    QCOMPARE(*p.etaS, 60);
    QCOMPARE(*p.ramFreeMb, 12288);
    QCOMPARE(p.giantsCompiling, 2);
    QCOMPARE(p.inFlight, 5);
    QCOMPARE(p.phase, QStringLiteral("bound"));
    QVERIFY(!p.pausedForRam);
    const WarmupProgress noEta = std::get<WarmupProgress>(parse(R"j({"ev":"warmup_progress","done":0,"total":10,"keys_per_s":0,"phase":"giants","paused_for_ram":true})j"));
    QVERIFY(!noEta.etaS.has_value());
    QVERIFY(noEta.pausedForRam);
    const WarmupDone d = std::get<WarmupDone>(parse(R"j({"ev":"warmup_done","built":41890,"failed":16,"left":16,"too_big":0,"took_s":812.4,"complete":true,"cancelled":false,"code":0})j"));
    QCOMPARE(d.built, 41890);
    QCOMPARE(d.failed, 16);
    QCOMPARE(d.left, 16);
    QCOMPARE(d.tookS, 812.4);
    QVERIFY(d.complete);
    QVERIFY(!d.cancelled);
    // an emulator older than the field leaves `left` out: what is left of the pass is then unknown, not zero
    const WarmupDone noLeft = std::get<WarmupDone>(parse(R"j({"ev":"warmup_done","built":400,"failed":0,"too_big":0,"took_s":12.5,"complete":true,"cancelled":false,"code":0})j"));
    QCOMPARE(noLeft.left, qint64(-1));
    QCOMPARE(std::get<Error>(parse(R"j({"ev":"error","message":"another XSEmu process is running (XSEmu.exe 1234)"})j")).message,
             QStringLiteral("another XSEmu process is running (XSEmu.exe 1234)"));
}

void TestProtocol::invalidAndUnknown()
{
    QVERIFY(std::holds_alternative<Invalid>(parse("")));
    QVERIFY(std::holds_alternative<Invalid>(parse("not json")));
    QVERIFY(std::holds_alternative<Invalid>(parse("[1,2]")));
    QVERIFY(std::holds_alternative<Invalid>(parse(R"j({"cmd":"pause"})j")));
    QCOMPARE(std::get<Unknown>(parse(R"j({"ev":"future_thing","x":1})j")).ev, QStringLiteral("future_thing"));
    QVERIFY(std::holds_alternative<Stats>(parse("  {\"ev\":\"stats\"}\r\n")));
}

void TestProtocol::commands()
{
    QCOMPARE(Command::pause(), QByteArray(R"j({"cmd":"pause"})j" "\n"));
    QCOMPARE(Command::resume(), QByteArray(R"j({"cmd":"resume"})j" "\n"));
    QCOMPARE(Command::stop(), QByteArray(R"j({"cmd":"stop"})j" "\n"));
    QCOMPARE(Command::focus(), QByteArray(R"j({"cmd":"focus"})j" "\n"));
    QCOMPARE(Command::cancel(), QByteArray(R"j({"cmd":"cancel"})j" "\n"));
    QCOMPARE(Command::overlay(true), QByteArray(R"j({"cmd":"overlay","on":true})j" "\n"));
    QCOMPARE(Command::overlay(false), QByteArray(R"j({"cmd":"overlay","on":false})j" "\n"));
}

void TestProtocol::settings()
{
    const Settings s = std::get<Settings>(parse(
        R"j({"ev":"settings","schema":[{"id":"present.vsync","group":"Present","label":"Vsync","help":"h","apply":"live","default":true,"type":"bool"},)j"
        R"j({"id":"present.frame_cap","group":"Present","label":"Frame cap","help":"","apply":"live","default":0,"type":"int","min":0,"max":360,"unit":"fps"},)j"
        R"j({"id":"overlay.scale","group":"Overlay","label":"Scale","help":"","apply":"restart","default":1.0,"type":"float","min":0.5,"max":2.0,"unit":"x"},)j"
        R"j({"id":"overlay.corner","group":"Overlay","label":"Corner","help":"","apply":"live","default":"left","type":"choice","options":["left","right"]},)j"
        R"j({"id":"future.thing","type":"vector"}, 7],)j"
        R"j("values":{"present.vsync":false,"present.frame_cap":60,"overlay.scale":1.5,"overlay.corner":"right"}})j"));
    QCOMPARE(s.schema.size(), 5);
    const SettingDef& vsync = s.schema[0];
    QCOMPARE(vsync.id, QStringLiteral("present.vsync"));
    QCOMPARE(vsync.group, QStringLiteral("Present"));
    QCOMPARE(vsync.label, QStringLiteral("Vsync"));
    QCOMPARE(vsync.help, QStringLiteral("h"));
    QCOMPARE_ENUM(vsync.type, SettingType::Bool);
    QCOMPARE_ENUM(vsync.apply, SettingApply::Live);
    QCOMPARE(vsync.defaultValue, QJsonValue(true));
    QVERIFY(!vsync.min.has_value());
    const SettingDef& cap = s.schema[1];
    QCOMPARE_ENUM(cap.type, SettingType::Int);
    QCOMPARE(*cap.min, 0.0);
    QCOMPARE(*cap.max, 360.0);
    QCOMPARE(cap.unit, QStringLiteral("fps"));
    QCOMPARE(cap.defaultValue.toInt(), 0);
    const SettingDef& scale = s.schema[2];
    QCOMPARE_ENUM(scale.type, SettingType::Float);
    QCOMPARE_ENUM(scale.apply, SettingApply::Restart);
    QCOMPARE(*scale.min, 0.5);
    const SettingDef& corner = s.schema[3];
    QCOMPARE_ENUM(corner.type, SettingType::Choice);
    QCOMPARE(corner.options, (QStringList{QStringLiteral("left"), QStringLiteral("right")}));
    QCOMPARE(corner.defaultValue, QJsonValue(QStringLiteral("left")));
    // a type this launcher does not know yet is kept, with its name; a schema entry that is no object is skipped
    QCOMPARE_ENUM(s.schema[4].type, SettingType::Unknown);
    QCOMPARE(s.schema[4].rawType, QStringLiteral("vector"));
    QCOMPARE_ENUM(s.schema[4].apply, SettingApply::Unknown);
    QCOMPARE(s.values.size(), 4);
    QCOMPARE(s.values.value(QStringLiteral("present.frame_cap")).toInt(), 60);
    QCOMPARE(s.values.value(QStringLiteral("overlay.corner")).toString(), QStringLiteral("right"));

    const Settings empty = std::get<Settings>(parse(R"j({"ev":"settings"})j"));
    QVERIFY(empty.schema.isEmpty());
    QVERIFY(empty.values.isEmpty());
}

void TestProtocol::settingChangesAndErrors()
{
    const Setting s = std::get<Setting>(parse(R"j({"ev":"setting","id":"present.frame_cap","value":60,"source":"overlay"})j"));
    QCOMPARE(s.id, QStringLiteral("present.frame_cap"));
    QCOMPARE(s.value, QJsonValue(60));
    QCOMPARE(s.source, QStringLiteral("overlay"));
    QCOMPARE(std::get<Setting>(parse(R"j({"ev":"setting","id":"overlay.corner","value":"right","source":"launcher"})j")).value, QJsonValue(QStringLiteral("right")));
    QCOMPARE(std::get<Setting>(parse(R"j({"ev":"setting","id":"present.vsync","value":false,"source":"launcher"})j")).value, QJsonValue(false));
    const SettingError e = std::get<SettingError>(parse(R"j({"ev":"setting_error","id":"present.nope","message":"no setting is called present.nope"})j"));
    QCOMPARE(e.id, QStringLiteral("present.nope"));
    QCOMPARE(e.message, QStringLiteral("no setting is called present.nope"));

    QCOMPARE(Command::set(QStringLiteral("present.frame_cap"), 60), QByteArray(R"j({"cmd":"set","id":"present.frame_cap","value":60})j" "\n"));
    QCOMPARE(Command::set(QStringLiteral("present.vsync"), false), QByteArray(R"j({"cmd":"set","id":"present.vsync","value":false})j" "\n"));
    QCOMPARE(Command::set(QStringLiteral("overlay.scale"), 1.5), QByteArray(R"j({"cmd":"set","id":"overlay.scale","value":1.5})j" "\n"));
    QCOMPARE(Command::set(QStringLiteral("overlay.corner"), QStringLiteral("right")), QByteArray(R"j({"cmd":"set","id":"overlay.corner","value":"right"})j" "\n"));
    QCOMPARE(Command::settings(), QByteArray(R"j({"cmd":"settings"})j" "\n"));
}

QTEST_GUILESS_MAIN(TestProtocol)
#include "tst_protocol.moc"
