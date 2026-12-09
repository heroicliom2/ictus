`timescale 1ns/1ps
module initial_test_tb;
    reg clk = 0;
    reg step = 1;
    wire [7:0] count, flag, doubled;
    wire [3:0] mem_out;
    integer n;

    initial_test dut(.clk(clk), .step(step), .count(count), .flag(flag),
                     .doubled(doubled), .mem_out(mem_out));

    always #5 clk = ~clk;

    initial begin
        #1 $display("%0d %0d %0d %0d", count, flag, doubled, mem_out);
        for (n = 0; n < 6; n = n + 1) begin
            @(negedge clk);
            step = (n != 2);
            #1 $display("%0d %0d %0d %0d", count, flag, doubled, mem_out);
        end
        $finish;
    end
endmodule
