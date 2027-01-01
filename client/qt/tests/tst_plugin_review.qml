import QtQuick
import QtTest
import Streaming.Ui 1.0 as Ui

TestCase {
    name: "PluginReview"
    Ui.PluginReview { id: review }
    property var calls: []
    function submit(action, args) { calls.push([action, args]); }
    function cleanup() { review.cancel(); calls = []; }
    function test_install() {
        const row = {id:"a", repo:"source", contract:"post-process/luma-lut/1", review:{pin:"one"}};
        review.install(row, submit);
        verify(review.message.includes("No plugin code"));
        review.cancel(); review.accept();
        compare(calls, []);
        review.install(row, submit);
        row.review.pin = "two";
        review.accept(); review.accept();
        compare(calls, [["install", ["source", "a", "one"]]]);
    }
    function test_update() {
        const row = {id:"a", contract:"post-process/luma-lut/1"};
        review.update(row, submit);
        compare(calls, [["update", ["a"]]]);
        row.review = {contract:"controller/face-map/1", pin:"new"};
        review.update(row, submit);
        verify(review.message.includes("controller") && review.message.includes("brightness"));
        compare(calls.length, 1);
        review.accept();
        compare(calls[1], ["update", ["a", "new"]]);
    }
    function test_local() {
        review.local("a", false, true, true, submit);
        verify(review.message.includes("GPU") && review.message.includes("administrator"));
        review.cancel();
        review.local("b", true, true, true, submit);
        verify(!review.message.includes("GPU"));
        review.accept();
        compare(calls, [["install-native", ["b"]]]);
    }
    function test_modules() {
        const held = {configured:true, id:"x", approval:"x:pin"};
        verify(Ui.PluginPermissions.moduleNotice({mode:"install", modules:[held]}).includes("Auto-update paused"));
        compare(Ui.PluginPermissions.moduleNotice({modules:[]}), "");
        Ui.PluginPermissions.updateModules({run:submit}, held, "x");
        compare(calls, [["approve", "x:pin"]]);
        const warning = Ui.PluginPermissions.moduleWarning(held, []);
        verify(warning.includes("new permissions"));
        verify(warning.includes("stays installed"));
        // Local playback grants are not only data sent to the paired PC.
        verify(!warning.includes("send new or different data to your paired PC"));
        verify(Ui.PluginPermissions.moduleWarning(null, [held]).includes("review new access"));
        compare(Ui.PluginPermissions.moduleWarning(null, []), "");
    }
}
