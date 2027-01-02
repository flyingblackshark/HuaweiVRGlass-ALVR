package com.lht.huaweivr.alvr;

import com.lht.huaweivr.alvr.HuaweiVrLauncherActivity.TrustPollPolicy;

/** Unit tests for {@link TrustPollPolicy} backoff, retry cap, reset, and timeout behavior. */
public final class TrustPollPolicyTest {
    public static void main(String[] args) {
        testPendingTrustResetsErrorsAndKeepsBaseInterval();
        testExponentialBackoffAndMaxErrorCap();
        testBackoffDelayCapsWithoutOverflow();
        testTimeoutStopsPendingTrustAndErrorPaths();
        testResetRestartsErrorCountAndTimeoutWindow();
        System.out.println("All TrustPollPolicyTest assertions passed.");
    }

    private static void testPendingTrustResetsErrorsAndKeepsBaseInterval() {
        TrustPollPolicy policy = TrustPollPolicy.createDefault();
        policy.reset(10_000L);

        TrustPollPolicy.Decision err1 = policy.onError(11_000L);
        assertEquals(TrustPollPolicy.ACTION_CONTINUE, err1.action, "first error should retry");
        assertEquals(2000L, err1.nextDelayMs, "first error delay");
        assertEquals(1, policy.getConsecutiveErrors(), "error count after first error");

        TrustPollPolicy.Decision err2 = policy.onError(13_000L);
        assertEquals(TrustPollPolicy.ACTION_CONTINUE, err2.action, "second error should retry");
        assertEquals(4000L, err2.nextDelayMs, "second error delay");
        assertEquals(2, policy.getConsecutiveErrors(), "error count after second error");

        TrustPollPolicy.Decision pending = policy.onPendingTrust(17_000L);
        assertEquals(TrustPollPolicy.ACTION_CONTINUE, pending.action, "pending trust should continue");
        assertEquals(1000L, pending.nextDelayMs, "pending trust keeps 1s interval");
        assertEquals(0, policy.getConsecutiveErrors(), "pending trust resets consecutive errors");

        TrustPollPolicy.Decision errAfterReset = policy.onError(18_000L);
        assertEquals(TrustPollPolicy.ACTION_CONTINUE, errAfterReset.action, "error after reset retries");
        assertEquals(2000L, errAfterReset.nextDelayMs, "backoff restarts from 2s after reset");
    }

    private static void testExponentialBackoffAndMaxErrorCap() {
        TrustPollPolicy policy = TrustPollPolicy.createDefault();
        policy.reset(0L);

        long[] expectedDelays = new long[] { 2000L, 4000L, 8000L, 16_000L };
        long now = 1000L;
        for (int i = 0; i < expectedDelays.length; i++) {
            TrustPollPolicy.Decision decision = policy.onError(now);
            assertEquals(
                    TrustPollPolicy.ACTION_CONTINUE,
                    decision.action,
                    "error #" + (i + 1) + " should continue");
            assertEquals(
                    expectedDelays[i],
                    decision.nextDelayMs,
                    "error #" + (i + 1) + " exponential backoff delay");
            now += decision.nextDelayMs;
        }

        TrustPollPolicy.Decision capped = policy.onError(now);
        assertEquals(
                TrustPollPolicy.ACTION_STOP_MAX_ERRORS,
                capped.action,
                "5th consecutive error should stop polling");
        assertEquals(0L, capped.nextDelayMs, "stopped decision has 0 delay");
    }

    private static void testBackoffDelayCapsWithoutOverflow() {
        TrustPollPolicy policy = new TrustPollPolicy(1000L, 16_000L, 100, 600_000L);
        policy.reset(0L);

        assertEquals(1000L, policy.computeBackoffDelayMs(0), "0 errors uses base interval");
        assertEquals(2000L, policy.computeBackoffDelayMs(1), "1 error -> 2s");
        assertEquals(4000L, policy.computeBackoffDelayMs(2), "2 errors -> 4s");
        assertEquals(8000L, policy.computeBackoffDelayMs(3), "3 errors -> 8s");
        assertEquals(16_000L, policy.computeBackoffDelayMs(4), "4 errors -> 16s");
        assertEquals(16_000L, policy.computeBackoffDelayMs(5), "5 errors capped at 16s");
        assertEquals(16_000L, policy.computeBackoffDelayMs(50), "large error count capped without overflow");
    }

    private static void testTimeoutStopsPendingTrustAndErrorPaths() {
        TrustPollPolicy policy = TrustPollPolicy.createDefault();
        policy.reset(5000L);

        TrustPollPolicy.Decision beforeTimeout = policy.onPendingTrust(5000L + 119_999L);
        assertEquals(TrustPollPolicy.ACTION_CONTINUE, beforeTimeout.action, "just before timeout continues");

        TrustPollPolicy.Decision atTimeout = policy.onPendingTrust(5000L + 120_000L);
        assertEquals(TrustPollPolicy.ACTION_STOP_TIMEOUT, atTimeout.action, "pending trust stops at timeout");
        assertEquals(0L, atTimeout.nextDelayMs, "timeout delay is 0");

        policy.reset(20_000L);
        TrustPollPolicy.Decision errorAtTimeout = policy.onError(20_000L + 120_000L);
        assertEquals(
                TrustPollPolicy.ACTION_STOP_TIMEOUT,
                errorAtTimeout.action,
                "error path stops with timeout once overall deadline expires");
    }

    private static void testResetRestartsErrorCountAndTimeoutWindow() {
        TrustPollPolicy policy = TrustPollPolicy.createDefault();
        policy.reset(0L);
        policy.onError(1000L);
        policy.onError(3000L);
        assertEquals(2, policy.getConsecutiveErrors(), "accumulated errors before reset");

        policy.reset(200_000L);
        assertEquals(0, policy.getConsecutiveErrors(), "reset clears error count");

        TrustPollPolicy.Decision decision = policy.onPendingTrust(250_000L);
        assertEquals(TrustPollPolicy.ACTION_CONTINUE, decision.action, "new timeout window is active");
        assertEquals(1000L, decision.nextDelayMs, "base interval after reset");
    }

    private static void assertEquals(long expected, long actual, String message) {
        if (expected != actual) {
            throw new AssertionError(message + ": expected=" + expected + ", actual=" + actual);
        }
    }
}
