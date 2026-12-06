// Disassemble the window around the [obj+0x2f8] store at 0x636f7ee and
// decompile the +0x160 hooks found in _nv059175rm.
import ghidra.app.script.GhidraScript;
import ghidra.app.cmd.disassemble.DisassembleCommand;
import ghidra.app.cmd.function.CreateFunctionCmd;
import ghidra.app.decompiler.*;
import ghidra.program.model.address.*;
import ghidra.program.model.listing.*;
import ghidra.program.model.symbol.*;
import java.nio.file.*;

public class DumpRegion extends GhidraScript {
    private String dec(Function f) {
        DecompInterface i = new DecompInterface();
        i.toggleCCode(true);
        i.toggleSyntaxTree(true);
        i.openProgram(currentProgram);
        DecompileResults r = i.decompileFunction(f, 180, monitor);
        i.dispose();
        return r != null && r.decompileCompleted() ? r.getDecompiledFunction().getC() : "fail\n";
    }
    @Override
    public void run() throws Exception {
        StringBuilder sb = new StringBuilder();
        sb.append("exe=").append(currentProgram.getExecutablePath()).append("\n");
        Address a = toAddr(0x636f760L), b = toAddr(0x636f860L);
        AddressSet set = new AddressSet(a, b);
        new DisassembleCommand(set, null, true).applyTo(currentProgram, monitor);
        sb.append("\n===== disassembly 0x636f760..0x636f860 =====\n");
        InstructionIterator it = currentProgram.getListing().getInstructions(set, true);
        while (it.hasNext()) sb.append(it.next()).append("\n");
        Function f = currentProgram.getFunctionManager().getFunctionContaining(toAddr(0x636f7eeL));
        sb.append("\ncontaining function: ").append(f == null ? "none" : f.getName() + "@" + f.getEntryPoint()).append("\n");
        if (f == null) {
            // Walk back to the nearest push rbp / endbr64 and create a function there.
            Address p = toAddr(0x636f7eeL);
            for (int i = 0; i < 0x600; i++) {
                p = p.subtract(1);
                int v = getByte(p) & 0xff;
                if (v == 0x55) {
                    Function g = getFunctionAt(p);
                    if (g == null) {
                        new CreateFunctionCmd(null, p, new AddressSet(p, b), SourceType.USER_DEFINED).applyTo(currentProgram, monitor);
                        g = getFunctionAt(p);
                    }
                    if (g != null) { f = g; break; }
                }
            }
            sb.append("created function: ").append(f == null ? "none" : f.getName() + "@" + f.getEntryPoint()).append("\n");
        }
        if (f != null) sb.append("\n===== ").append(f.getName()).append(" =====\n").append(dec(f));
        for (String n : new String[] { "_nv016267rm", "_nv016266rm" }) {
            Symbol s = null;
            for (Symbol x : currentProgram.getSymbolTable().getSymbols(n)) { s = x; break; }
            if (s == null) { sb.append("\nMISSING ").append(n).append("\n"); continue; }
            Function g = currentProgram.getFunctionManager().getFunctionAt(s.getAddress());
            sb.append("\n===== ").append(n).append(" @ ").append(s.getAddress()).append(" =====\n");
            sb.append(g != null ? dec(g) : "no function\n");
        }
        Files.write(Paths.get("/home/master/analysis/ghidra-gv100/region-dump.txt"), sb.toString().getBytes());
        println("wrote region-dump.txt");
    }
}
