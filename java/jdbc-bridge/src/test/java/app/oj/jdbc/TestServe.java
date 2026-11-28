package app.oj.jdbc;

import org.json.JSONObject;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;

/** 双工 serve 测试驱动：首帧（connect）单独发并等响应落地，再发余下帧。
 *  生产宿主契约：handle 由 connect 响应分配，宿主拿到 handle 前不可能引用它；
 *  v0.1.147 起 connect 移出读线程异步执行，一把梭全帧（StringReader 预置全部
 *  请求）会与在途 connect 竞争出 "unknown handle"——blast 写法是内联 connect
 *  时代的化石，不代表生产时序。 */
final class TestServe {
    private TestServe() {}

    static List<JSONObject> frames(String... reqs) throws Exception {
        // 管道缓冲给足：serve 写响应与测试写请求并发，缓冲太小会双写互堵。
        PipedInputStream inPipe = new PipedInputStream(1 << 20);
        PipedOutputStream stdin = new PipedOutputStream(inPipe);
        PipedOutputStream outPipe = new PipedOutputStream();
        PipedInputStream outRead = new PipedInputStream(outPipe, 1 << 20);
        BufferedReader responses = new BufferedReader(
                new InputStreamReader(outRead, StandardCharsets.UTF_8));
        Thread t = new Thread(() -> {
            try {
                Bridge.serve(
                        new BufferedReader(new InputStreamReader(inPipe, StandardCharsets.UTF_8)),
                        new BufferedWriter(new OutputStreamWriter(outPipe, StandardCharsets.UTF_8)));
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        }, "test-serve");
        t.setDaemon(true);
        t.start();
        List<JSONObject> frames = new ArrayList<>();
        BufferedWriter w = new BufferedWriter(new OutputStreamWriter(stdin, StandardCharsets.UTF_8));
        w.write(reqs[0]);
        w.newLine();
        w.flush();
        frames.add(new JSONObject(responses.readLine()));
        for (int i = 1; i < reqs.length; i++) {
            w.write(reqs[i]);
            w.newLine();
        }
        w.flush();
        stdin.close(); // EOF → serve drain 后返回
        t.join(60_000);
        if (t.isAlive()) {
            throw new IllegalStateException("serve did not finish within 60s after EOF");
        }
        outPipe.close(); // serve 已退出：关写端，reader 才能读到 EOF（否则 readLine 永阻塞）
        String l;
        while ((l = responses.readLine()) != null) {
            if (!l.isEmpty()) {
                frames.add(new JSONObject(l));
            }
        }
        return frames;
    }
}
