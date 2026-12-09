`timescale 1ns/1ps
module wide_test_tb;
    reg clk = 0;
    reg [31:0] din = 0;
    reg [7:0] idx = 0;
    wire [31:0] mid, top;
    wire [7:0] flags;
    wire [15:0] picked;
    integer n, seed = 7;

    wide_test dut(.clk(clk), .din(din), .idx(idx), .mid(mid), .top(top),
                  .flags(flags), .picked(picked));

    always #5 clk = ~clk;

    initial begin
        // Registers start at x in Icarus; clear them through the ports
        // first, so every printed value is defined.
        din = 0;
        for (n = 0; n < 8; n = n + 1) @(negedge clk);
        for (n = 0; n < 60; n = n + 1) begin
            din = $random(seed);
            idx = {$random(seed)} % 136;
            @(negedge clk);
            #1 $display("%0d %0d %0d %0d %0d %0d", din, idx, mid, top, flags, picked);
        end
        $finish;
    end
endmodule
